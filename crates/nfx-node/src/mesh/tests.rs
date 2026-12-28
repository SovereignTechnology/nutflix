//! Unit tests of the mesh endpoint's signaling rules, driven event by event with no relay:
//! the glare rule, the bounds, failure and backoff, and leaving a room; and the STUN servers it
//! learns from beacons, the creator's for routine use and any seeder's for the fallback
//! (NFX-10 §1).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfx_proto::event::Event;
use nfx_proto::signal::{self, Parsed, Room, Session};
use str0m::change::{SdpOffer, SdpPendingOffer};
use str0m::{Candidate, Rtc};
use tokio::net::UdpSocket;

use super::book::{OfferBackoff, PENDING_OFFERS_PER_ROOM, PresenceBook, SeenIds, SenderLimiter};
use super::{
    Admitted, Control, FAILURES_KEPT, FailStage, LinkFailure, MAX_NAMED, MAX_PEERS_PER_ROOM,
    MAX_ROOMS, MeshStatus, NAMED_PER_KEY, NostrStun, PRESENCE_MIN_GAP, Revision, RoomKind,
    RoomSpec, RoomState, State, Stun, StunFallback, stream_room_files,
};
use crate::file_serve::{FileChan, VideoFiles};
use crate::nostr::to_nostr;
use crate::rtc_serve::{Swarm, Uploader};
use crate::store::ContentStore;
use crate::unix_now;

const SWARM: &str = "nfx/1/web/nfx:mainnet:1:salt-flats-dusk/720p";
const ME: [u8; 32] = [0x42; 32];

async fn state(max_peers: usize) -> State {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let base = socket.local_addr().unwrap();
    let dir = std::env::temp_dir().join(format!(
        "nfx-mesh-unit-{}-{}",
        std::process::id(),
        hex::encode(super::random::<6>().unwrap())
    ));
    let store = Arc::new(crate::store::FsStore::open(&dir).unwrap());
    let now = Instant::now();
    let later = now + Duration::from_secs(3600);
    let mut s = State {
        session: Session::new(ME, [9; 16]).unwrap(),
        client: nostr_sdk::prelude::Client::default(),
        uploader: Uploader::new(socket, store, now),
        base,
        public: None,
        stun: Stun::new(vec![], now),
        nostr_stun: None,
        fallback: StunFallback::default(),
        portmapped: None,
        gathered: true,
        started: now,
        rooms: HashMap::new(),
        waiting: Vec::new(),
        files: HashMap::new(),
        file_revisions: Vec::new(),
        withdrawn: HashMap::new(),
        files_withdrawn: HashMap::new(),
        holdings: HashMap::new(),
        subs: Vec::new(),
        replaced_on: std::collections::HashSet::new(),
        left_connects: HashMap::new(),
        sub_seq: 0,
        next_sub_check: later,
        next_refresh: later,
        links: Vec::new(),
        max_peers,
        max_per_room: MAX_PEERS_PER_ROOM.min(max_peers),
        next_presence: later,
        status: Arc::new(Mutex::new(MeshStatus::default())),
        counts: MeshStatus::default(),
        sent: Vec::new(),
    };
    s.stun.next_round = later;
    let room = Room::derive(SWARM);
    s.rooms.insert(
        room.pubkey().to_owned(),
        RoomState {
            room,
            swarm: Swarm {
                segments: vec![],
                loaded: vec![],
            },
            presence: PresenceBook::default(),
            seen: SeenIds::default(),
            limiter: SenderLimiter::default(),
            backoff: OfferBackoff::default(),
            last_connect: None,
            presence_due: None,
            video: "nfx:mainnet:1:salt-flats-dusk".into(),
            kind: RoomKind::Stream,
            files: VideoFiles::default(),
            owners: Vec::new(),
        },
    );
    s
}

/// Peer sessions with keys above and below this node's, in a fixed order.
fn peers() -> (Vec<Session>, Vec<Session>) {
    let me = Session::new(ME, [9; 16]).unwrap();
    let (mut hi, mut lo) = (vec![], vec![]);
    for i in 1..=60u8 {
        let s = Session::new([i; 32], [i; 16]).unwrap();
        if signal::offers_to(me.pubkey(), s.pubkey()) {
            hi.push(s);
        } else {
            lo.push(s);
        }
    }
    assert!(hi.len() >= 8 && lo.len() >= 8, "{} {}", hi.len(), lo.len());
    (hi, lo)
}

fn room() -> Room {
    Room::derive(SWARM)
}

/// A manifest of the room's video, by the creator `aa…a`: what serves it.
fn owner() -> String {
    manifest_of('a')
}

/// The manifest address of the room's video by the creator `c…c` (64 hex digits).
fn manifest_of(c: char) -> String {
    format!(
        "38504:{}:nfx:mainnet:1:salt-flats-dusk",
        c.to_string().repeat(64)
    )
}

/// The revision of `manifest_a` dated `created_at`, whose hash list is `root`.
fn rev(manifest_a: &str, created_at: u64, root: &str) -> Revision {
    Revision {
        manifest_a: manifest_a.to_owned(),
        created_at,
        root: root.to_owned(),
    }
}

/// The room's video's stream room of rendition `id`, joined for `owner`.
fn stream_spec(id: &str, owner: &Revision) -> RoomSpec {
    let video = "nfx:mainnet:1:salt-flats-dusk";
    RoomSpec {
        room: Room::derive(&format!("nfx/1/web/{video}/{id}")),
        segments: vec![],
        video: video.into(),
        kind: RoomKind::Stream,
        owner: owner.clone(),
    }
}

fn feed(s: &mut State, ev: &Event) {
    s.on_event(&to_nostr(ev).unwrap());
}

fn tag<'a>(ev: &'a Event, name: &str) -> Option<&'a str> {
    ev.tag_values(name)
        .next()
        .and_then(|v| v.first())
        .map(String::as_str)
}

/// A browser's offer: a full ICE agent on loopback, one data channel.
fn browser_offer() -> (Rtc, SdpPendingOffer, String) {
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host("127.0.0.1:50000".parse().unwrap(), "udp").unwrap());
    let mut api = rtc.sdp_api();
    api.add_channel("webtorrent".into());
    let (offer, pending) = api.apply().unwrap();
    (rtc, pending, offer.to_sdp_string())
}

fn offer_from(peer: &Session, at: u64, nonce: u8) -> Event {
    let (_, _, sdp) = browser_offer();
    let me = Session::new(ME, [9; 16]).unwrap();
    peer.offer(&room(), me.pubkey(), &sdp, &[nonce; 32], at)
        .unwrap()
}

#[tokio::test]
async fn presence_keeps_10_s_apart_and_one_due_sooner_waits() {
    let mut s = state(16).await;
    let r = s.rooms.get_mut(room().pubkey()).unwrap();
    let t0 = Instant::now();
    assert!(r.presence_now(t0), "the first goes at once");
    assert!(
        !r.presence_now(t0 + Duration::from_secs(4)),
        "4 s later it waits"
    );
    assert_eq!(r.presence_due, Some(t0 + PRESENCE_MIN_GAP));
    assert!(
        !r.presence_now(t0 + Duration::from_secs(7)),
        "one deferred serves the next"
    );
    assert_eq!(
        r.presence_due,
        Some(t0 + PRESENCE_MIN_GAP),
        "and is not pushed back"
    );
    assert!(r.presence_now(t0 + PRESENCE_MIN_GAP), "at the gap it goes");
    assert_eq!(r.presence_due, None);
    assert_eq!(r.last_connect, Some(t0 + PRESENCE_MIN_GAP));
    assert!(PRESENCE_MIN_GAP >= Duration::from_secs(10), "NFX-04 §2");
}

#[tokio::test]
async fn the_lower_key_offers_and_its_offer_stands() {
    let mut s = state(16).await;
    let (hi, lo) = peers();
    let now = unix_now();

    // A higher key's presence: this node offers, once.
    feed(&mut s, &hi[0].connect(&room(), now).unwrap());
    assert_eq!(s.links.len(), 1);
    assert!(s.links[0].offerer && s.links[0].pending.is_some());
    let ours = s.sent.last().unwrap().clone();
    assert_eq!(tag(&ours, "t"), Some("offer"));
    assert_eq!(tag(&ours, "p"), Some(hi[0].pubkey()));
    feed(&mut s, &hi[0].connect(&room(), now).unwrap());
    assert_eq!(s.links.len(), 1, "the same presence again");

    // A lower key's presence: it offers, so this node waits, and says once more, out of
    // turn, that it is here (the newcomer heard none of its earlier presence).
    let sent = s.sent.len();
    feed(&mut s, &lo[0].connect(&room(), now).unwrap());
    assert_eq!(s.links.len(), 1);
    assert_eq!(s.sent.len(), sent + 1);
    assert_eq!(tag(s.sent.last().unwrap(), "t"), Some("connect"));
    feed(&mut s, &lo[1].connect(&room(), now).unwrap());
    assert_eq!(
        s.sent.len(),
        sent + 1,
        "never two presences within 10 s (NFX-04 §2)"
    );
    let r = s.rooms.get(room().pubkey()).unwrap();
    let (Some(last), Some(due)) = (r.last_connect, r.presence_due) else {
        panic!("the second newcomer's presence is deferred, not dropped")
    };
    assert_eq!(due, last + PRESENCE_MIN_GAP);

    // Glare: the higher key offers while ours is pending. Ours (the lower key's) stands.
    feed(&mut s, &offer_from(&hi[0], now, 1));
    assert_eq!(s.links.len(), 1);
    assert!(s.links[0].offerer && s.links[0].pending.is_some());

    // The lower key's offer is answered, with `e` naming it.
    let offer = offer_from(&lo[0], now, 2);
    feed(&mut s, &offer);
    assert_eq!(s.links.len(), 2);
    assert!(!s.links[1].offerer);
    let answer = s.sent.last().unwrap().clone();
    assert_eq!(tag(&answer, "t"), Some("answer"));
    assert_eq!(tag(&answer, "e"), Some(offer.id.as_str()));
    // The answer opens for the peer to an SDP that names this node's candidate.
    let Parsed::Ours(r) = signal::read(&answer, room().pubkey(), lo[0].pubkey(), now).unwrap()
    else {
        panic!("ours")
    };
    let sdp = lo[0].open(&r).unwrap();
    assert!(
        sdp.contains(&format!("{} {} typ host", s.base.ip(), s.base.port())),
        "{sdp}"
    );
    // The same event again, or another offer while it is answered: nothing new.
    feed(&mut s, &offer);
    feed(&mut s, &offer_from(&lo[0], now, 3));
    assert_eq!(s.links.len(), 2);
    assert_eq!(s.counts.answers, 1);

    // An answer to another offer is ignored; the one to ours is applied.
    let Parsed::Ours(r) = signal::read(&ours, room().pubkey(), hi[0].pubkey(), now).unwrap() else {
        panic!("ours")
    };
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host("127.0.0.1:50001".parse().unwrap(), "udp").unwrap());
    let their = rtc
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&hi[0].open(&r).unwrap()).unwrap())
        .unwrap()
        .to_sdp_string();
    let me = s.session.pubkey().to_owned();
    let wrong = hi[0]
        .answer(&room(), &me, &"0".repeat(64), &their, &[4; 32], now)
        .unwrap();
    feed(&mut s, &wrong);
    assert!(s.links[0].pending.is_some());
    let right = hi[0]
        .answer(&room(), &me, &ours.id, &their, &[5; 32], now)
        .unwrap();
    feed(&mut s, &right);
    assert!(s.links[0].pending.is_none(), "the answer is applied");
}

#[tokio::test]
async fn an_offer_or_answer_with_audio_or_video_is_refused_and_the_endpoint_goes_on() {
    let mut s = state(16).await;
    let (hi, lo) = peers();
    let now = unix_now();
    let me = s.session.pubkey().to_owned();
    let media = crate::rtc_serve::media_offers();

    // As an offer: no answer and no link.
    let sent = s.sent.len();
    for (n, sdp) in (1u8..).zip(&media) {
        let peer = &lo[usize::from(n) % lo.len()];
        feed(
            &mut s,
            &peer.offer(&room(), &me, sdp, &[n; 32], now).unwrap(),
        );
    }
    assert!(s.links.is_empty() && s.sent.len() == sent);
    assert_eq!(s.counts.answers, 0);

    // As the answer to this node's own offer: that link ends.
    feed(&mut s, &hi[0].connect(&room(), now).unwrap());
    let ours = s.sent.last().unwrap().clone();
    assert_eq!(tag(&ours, "t"), Some("offer"));
    let sdp = media[2].replace("a=setup:actpass", "a=setup:active");
    feed(
        &mut s,
        &hi[0]
            .answer(&room(), &me, &ours.id, &sdp, &[90; 32], now)
            .unwrap(),
    );
    assert!(s.links[0].refused && s.links[0].conn.dead);

    // Another peer's plain offer is answered as before.
    feed(&mut s, &offer_from(&hi[1], now, 91));
    assert_eq!(s.counts.answers, 1);
}

#[tokio::test]
async fn offers_and_connections_stay_within_their_bounds() {
    let (hi, lo) = peers();
    let now = unix_now();
    // At most four offers of ours await answers, so answering keeps its slots.
    let mut s = state(16).await;
    for p in &hi[..8] {
        feed(&mut s, &p.connect(&room(), now).unwrap());
    }
    assert_eq!(s.links.len(), PENDING_OFFERS_PER_ROOM);
    feed(&mut s, &offer_from(&lo[0], now, 1));
    assert_eq!(
        s.links.len(),
        PENDING_OFFERS_PER_ROOM + 1,
        "an offer is still answered"
    );

    // At most max_peers connections in all.
    let mut s = state(2).await;
    for p in &hi[..3] {
        feed(&mut s, &p.connect(&room(), now).unwrap());
    }
    assert_eq!(s.links.len(), 2);
    feed(&mut s, &offer_from(&lo[0], now, 1));
    assert_eq!(s.links.len(), 2, "full: the offer is not answered");
    assert_eq!(s.counts.answers, 0);
}

#[tokio::test]
async fn a_failed_offer_backs_off_and_events_that_fail_the_checks_are_not_taken() {
    let (hi, _) = peers();
    let now = unix_now();
    let mut s = state(16).await;

    // Stale or forged presence is dropped, and a forgery does not hide the real event.
    feed(&mut s, &hi[0].connect(&room(), now - 120).unwrap());
    assert!(s.links.is_empty(), "too old");
    let real = hi[0].connect(&room(), now).unwrap();
    let mut forged = real.clone();
    forged.sig = "0".repeat(128);
    feed(&mut s, &forged);
    assert!(s.links.is_empty());
    feed(&mut s, &real);
    assert_eq!(s.links.len(), 1, "the real event is taken");

    // Unanswered past its deadline: failed, and the next presence brings no offer.
    s.links[0].deadline = Instant::now() - Duration::from_secs(1);
    s.timeout().await;
    s.pump_all();
    assert!(s.links.is_empty());
    assert_eq!(s.counts.failed, 1);
    // ... and it is listed: ours was the offer, nobody answered, we named a host candidate.
    let f = &s.counts.failures;
    assert_eq!(f.len(), 1);
    assert_eq!(
        (f[0].seq, f[0].offerer, f[0].stage),
        (1, true, FailStage::NoAnswer)
    );
    assert_eq!(
        (f[0].local.as_str(), f[0].remote.as_str()),
        ("host 1", "none")
    );
    feed(&mut s, &hi[0].connect(&room(), now + 1).unwrap());
    assert!(s.links.is_empty(), "backing off");
}

/// A connection whose file channel served a start-up file whole (its `end` written) and no
/// segment served something: its end is no failure, and its peer is offered to again at its next
/// presence. One that opened and served nothing backs off.
#[tokio::test]
async fn a_link_that_served_only_start_up_files_is_offered_to_again() {
    let (hi, _) = peers();
    let now = unix_now();
    for (files_served, backs_off) in [(1, false), (0, true)] {
        let mut s = state(16).await;
        feed(&mut s, &hi[0].connect(&room(), now).unwrap());
        assert_eq!(s.links.len(), 1);
        let l = &mut s.links[0];
        let peer = l.conn.remote.clone();
        l.opened = true;
        l.conn.files_served = files_served;
        l.conn.dead = true;
        s.pump_all();
        assert!(s.links.is_empty());
        assert_eq!(s.counts.failed, 0, "it opened");
        assert_eq!(s.counts.served, 0, "segments only");
        let allowed = s.rooms[room().pubkey()]
            .backoff
            .allowed(&peer, Instant::now());
        assert_eq!(allowed, !backs_off, "{files_served} files served");
    }
}

/// Kinds are counted and nothing else is said: no address of ours or a peer's reaches a log.
fn only_kinds(x: &str) -> bool {
    x.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == ',')
}

#[tokio::test]
async fn an_answered_offer_that_never_opens_is_listed_with_how_far_it_got() {
    let (_, lo) = peers();
    let mut s = state(16).await;
    feed(&mut s, &offer_from(&lo[0], unix_now(), 1));
    assert_eq!(s.links.len(), 1, "answered");
    assert!(!s.links[0].offerer);
    // No packet ever arrives: ICE finds no pair within the answerer's wait.
    s.links[0].deadline = Instant::now() - Duration::from_secs(1);
    s.timeout().await;
    s.pump_all();
    assert!(s.links.is_empty());
    assert_eq!(s.counts.failed, 1);
    let f = &s.counts.failures;
    assert_eq!(f.len(), 1);
    assert_eq!(
        (f[0].seq, f[0].offerer, f[0].stage),
        (1, false, FailStage::NoIcePair)
    );
    // Their offer named one host candidate (the browser stand-in's); ours is the socket's.
    assert_eq!(
        (f[0].local.as_str(), f[0].remote.as_str()),
        ("host 1", "host 1")
    );
    assert!(only_kinds(&f[0].local) && only_kinds(&f[0].remote));
    // The status a caller reads carries it too.
    s.publish_status();
    assert_eq!(s.status.lock().unwrap().failures, s.counts.failures);
}

#[test]
fn the_stage_is_how_far_the_handshake_got_and_only_the_last_failures_are_kept() {
    let mut s = MeshStatus::default();
    for seq in 1..=(FAILURES_KEPT as u64 + 3) {
        s.failed = seq;
        s.push_failure(LinkFailure {
            seq,
            offerer: seq % 2 == 0,
            stage: FailStage::NoChannel,
            after_secs: 15,
            local: "host 1".into(),
            remote: "host 1, srflx 1".into(),
        });
    }
    assert_eq!(s.failures.len(), FAILURES_KEPT);
    assert_eq!(s.failures[0].seq, 4, "the three oldest are gone");
    assert_eq!(s.failures.last().map(|f| f.seq), Some(s.failed));
    assert!(s.failures.windows(2).all(|w| w[1].seq == w[0].seq + 1));
    // What the line says for each stage.
    for (stage, text) in [
        (FailStage::NoAnswer, "no answer"),
        (FailStage::AnswerRefused, "answer refused"),
        (FailStage::NoIcePair, "no ICE pair"),
        (FailStage::NoDtls, "ICE up, no DTLS"),
        (FailStage::NoChannel, "DTLS up, no data channel"),
    ] {
        assert_eq!(stage.to_string(), text);
    }
}

#[test]
fn candidate_kinds_are_counted_in_order_without_an_address() {
    let (_, _, sdp) = browser_offer();
    assert_eq!(super::sdp::candidate_kinds(&sdp), "host 1");
    assert_eq!(super::sdp::candidate_kinds("v=0\r\n"), "none");
    assert_eq!(
        super::sdp::count_kinds(["srflx", "host", "srflx", "srflx"].map(String::from)),
        "srflx 3, host 1"
    );
}

#[tokio::test]
async fn leaving_a_room_says_so_and_drops_its_connections() {
    let (hi, _) = peers();
    let mut s = state(16).await;
    feed(&mut s, &hi[0].connect(&room(), unix_now()).unwrap());
    assert_eq!(s.links.len(), 1);
    let r = rev(&owner(), 1, "");
    s.rooms
        .get_mut(room().pubkey())
        .unwrap()
        .owners
        .push((r, vec![]));
    s.control(Control::Forget {
        manifest_a: owner(),
        created_at: 1,
    })
    .await;
    assert!(s.rooms.is_empty());
    let bye = s.sent.last().unwrap();
    assert_eq!(tag(bye, "t"), Some("disconnect"));
    assert_eq!(tag(bye, "P"), Some(room().pubkey()));
    s.pump_all();
    assert!(s.links.is_empty());
    assert_eq!(s.counts.failed, 0, "leaving is no failure");
}

#[tokio::test]
async fn a_room_served_again_within_10_s_of_its_connect_waits_out_the_gap() {
    let mut s = state(16).await;
    let served = rev(&owner(), 1, "");
    let t0 = Instant::now();
    let joined = s.rooms.get_mut(room().pubkey()).unwrap();
    assert!(joined.presence_now(t0));
    joined.owners.push((served, vec![]));
    s.control(Control::Forget {
        manifest_a: owner(),
        created_at: 1,
    })
    .await;
    assert_eq!(tag(s.sent.last().unwrap(), "t"), Some("disconnect"));
    let sent = s.sent.len();
    // Served again: a later revision, the video republished after its deletion (NFX-02 §6).
    let served = rev(&owner(), 2, "");
    s.control(Control::Serve(vec![stream_spec("720p", &served)]))
        .await;
    assert_eq!(s.sent.len(), sent, "no connect inside the gap");
    let r = &s.rooms[room().pubkey()];
    assert_eq!(r.last_connect, Some(t0));
    assert_eq!(
        r.presence_due,
        Some(t0 + PRESENCE_MIN_GAP),
        "it is deferred"
    );
    assert!(s.left_connects.is_empty());

    // Left and served again after the gap: the connect goes at once.
    s.rooms.get_mut(room().pubkey()).unwrap().last_connect = Some(t0 - PRESENCE_MIN_GAP);
    s.control(Control::Forget {
        manifest_a: owner(),
        created_at: 2,
    })
    .await;
    assert!(s.left_connects.is_empty(), "an old connect is not kept");
    s.control(Control::Serve(vec![stream_spec(
        "720p",
        &rev(&owner(), 3, ""),
    )]))
    .await;
    assert_eq!(tag(s.sent.last().unwrap(), "t"), Some("connect"));
}

#[tokio::test]
async fn gathering_offers_the_mapping_a_stun_server_reports() {
    let mut s = state(16).await;
    // A configured server (`--mesh-stun`): trusted with what it reports.
    let server: SocketAddr = "127.0.0.1:3478".parse().unwrap();
    s.stun.servers = vec![server];
    s.stun.configured = vec![server];
    let now = Instant::now();
    s.stun_send(server, 0, now);
    let (&tid, _) = s.stun.pending.iter().next().unwrap();
    // A response from the server for that transaction, naming a public mapping.
    let mut resp = super::stun::binding_request(&tid).to_vec();
    resp[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
    resp[3] = 12;
    let port = 40000u16 ^ 0x2112;
    let cookie = [0x21u8, 0x12, 0xa4, 0x42];
    resp.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0, 1]);
    resp.extend_from_slice(&port.to_be_bytes());
    resp.extend([203u8, 0, 113, 9].iter().zip(cookie).map(|(a, b)| a ^ b));
    // From anywhere else it is not taken.
    assert!(!s.stun_response(&resp, "127.0.0.1:9999".parse().unwrap()));
    assert!(s.stun_response(&resp, server));
    let kinds: Vec<String> = s
        .candidates()
        .iter()
        .map(|c| format!("{} {}", c.kind(), c.addr()))
        .collect();
    assert_eq!(
        kinds,
        vec![
            format!("host {}", s.base),
            "srflx 203.0.113.9:40000".to_owned()
        ]
    );
    // A second answer to the same transaction is not taken.
    assert!(!s.stun_response(&resp, server));
}

/// One side of the simulated punch: an ICE agent behind a NAT that maps its one socket to one
/// public address for every destination (endpoint-independent mapping) and lets in only what
/// comes from an address the side has sent to (address- and port-dependent filtering): the
/// NAT test's "consistent" router. Or, `forwarded`, behind a DNAT that forwards its public
/// address to the socket and lets in what comes from anywhere.
struct Natted {
    rtc: Rtc,
    public: SocketAddr,
    /// Where the side takes every datagram as sent: its socket's address, or for a node told
    /// its public address, that address ([`State::arrival`]). Its ICE agent sends from it.
    arrives_as: SocketAddr,
    /// A DNAT's forwarded port: no filtering.
    forwarded: bool,
    /// Destinations this side has sent to, as its NAT remembers them.
    sent_to: Vec<SocketAddr>,
    open: bool,
}

impl Natted {
    /// A side whose socket is at `local`, behind a NAT that maps it to `public`.
    fn new(rtc: Rtc, local: SocketAddr, public: SocketAddr) -> Self {
        Self {
            rtc,
            public,
            arrives_as: local,
            forwarded: false,
            sent_to: vec![],
            open: false,
        }
    }
}

/// Run both sides until each sees the data channel open (true) or 30 simulated seconds pass.
/// A packet to a private address never crosses (the NATs route nothing between their LANs).
fn punch(a: &mut Natted, b: &mut Natted) -> bool {
    use str0m::net::{Protocol, Receive};
    use str0m::{Event as RtcEvent, Input, Output};
    let start = Instant::now();
    let mut now = start;
    while now < start + Duration::from_secs(30) {
        let mut wake = now + Duration::from_millis(50);
        for flip in [false, true] {
            let (src, dst) = if flip {
                (&mut *b, &mut *a)
            } else {
                (&mut *a, &mut *b)
            };
            while let Ok(out) = src.rtc.poll_output() {
                match out {
                    Output::Transmit(t) => {
                        assert_eq!(
                            t.source, src.arrives_as,
                            "every packet leaves the one socket"
                        );
                        if t.destination != dst.public {
                            continue;
                        }
                        src.sent_to.push(t.destination);
                        // The other NAT lets it in only if its side has sent to src's mapping
                        // (a DNAT's forwarded port lets in everything).
                        if !dst.forwarded && !dst.sent_to.contains(&src.public) {
                            continue;
                        }
                        let input = Input::Receive(
                            now,
                            Receive {
                                proto: Protocol::Udp,
                                source: src.public,
                                destination: dst.arrives_as,
                                contents: (&t.contents[..]).try_into().unwrap(),
                            },
                        );
                        if dst.rtc.accepts(&input) {
                            let _ = dst.rtc.handle_input(input);
                        }
                    }
                    Output::Event(RtcEvent::ChannelOpen(..)) => src.open = true,
                    Output::Event(_) => {}
                    Output::Timeout(t) => {
                        wake = wake.min(t);
                        break;
                    }
                }
            }
        }
        if a.open && b.open {
            return true;
        }
        now = wake.max(now + Duration::from_millis(1));
        let _ = a.rtc.handle_input(str0m::Input::Timeout(now));
        let _ = b.rtc.handle_input(str0m::Input::Timeout(now));
    }
    false
}

#[tokio::test]
async fn full_ice_punches_through_two_consistent_nats_where_ice_lite_cannot() {
    use str0m::change::SdpAnswer;
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    // This node behind NAT A, its socket's mapping learnt from STUN; a browser behind NAT B.
    let (node_local, node_public) = (sa("192.168.10.2:5000"), sa("203.0.113.11:5000"));
    let (web_local, web_public) = (sa("192.168.20.2:6000"), sa("203.0.113.12:6000"));
    let mut s = state(16).await;
    s.base = node_local;
    s.stun.servers = vec![sa("203.0.113.1:3478")];
    s.stun.mapped.insert(sa("203.0.113.1:3478"), node_public);
    let browser_rtc = || {
        let mut rtc = Rtc::builder().build(Instant::now());
        rtc.add_local_candidate(Candidate::host(web_local, "udp").unwrap());
        rtc.add_local_candidate(Candidate::server_reflexive(web_public, web_local, "udp").unwrap());
        rtc
    };

    // The node offers, as its agent is built for a room: host and srflx candidates.
    let mut node = s.new_rtc(Instant::now());
    let mut api = node.sdp_api();
    api.add_channel("nfx".into());
    let (offer, pending) = api.apply().unwrap();
    let offer = offer.to_sdp_string();
    assert!(offer.contains("203.0.113.11 5000 typ srflx"), "{offer}");
    let mut web = browser_rtc();
    let answer = web
        .sdp_api()
        .accept_offer(
            SdpOffer::from_sdp_string(&super::sdp::filter_candidates(&offer, web_local)).unwrap(),
        )
        .unwrap()
        .to_sdp_string();
    node.sdp_api()
        .accept_answer(
            pending,
            SdpAnswer::from_sdp_string(&super::sdp::filter_candidates(&answer, node_local))
                .unwrap(),
        )
        .unwrap();
    let mut a = Natted::new(node, node_local, node_public);
    let mut b = Natted::new(web, web_local, web_public);
    assert!(punch(&mut a, &mut b), "both ends check, so both NATs open");

    // Control: an ICE-lite agent (the bridge's), told as the NAT's public address the way
    // `--bridge-public` tells it, sends no checks, so its NAT never lets the browser's in.
    let mut lite = Rtc::builder().set_ice_lite(true).build(Instant::now());
    lite.add_local_candidate(Candidate::host(node_public, "udp").unwrap());
    let mut web = browser_rtc();
    let mut api = web.sdp_api();
    api.add_channel("webtorrent".into());
    let (offer, pending) = api.apply().unwrap();
    let answer = lite
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&offer.to_sdp_string()).unwrap())
        .unwrap();
    web.sdp_api().accept_answer(pending, answer).unwrap();
    let mut a = Natted::new(lite, node_public, node_public);
    let mut b = Natted::new(web, web_local, web_public);
    assert!(!punch(&mut a, &mut b));
}

/// What a candidate set comes to, as the status line shows it.
fn kinds(s: &State) -> Vec<String> {
    s.candidates()
        .iter()
        .map(|c| format!("{} {}", c.kind(), c.addr()))
        .collect()
}

/// The `a=candidate` lines of an SDP.
fn candidate_lines(sdp: &str) -> Vec<&str> {
    sdp.lines()
        .filter(|l| l.starts_with("a=candidate:"))
        .collect()
}

#[tokio::test]
async fn with_a_public_address_it_is_offered_first_and_no_address_that_is_not_public() {
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    // Bound behind a DNAT on a private address. The public address is offered as given
    // (nutflixd refuses one that is not public; a documentation address stands in for it here).
    let mut s = state(16).await;
    s.base = sa("10.0.0.28:7845");
    assert_eq!(kinds(&s), ["host 10.0.0.28:7845"], "without one, as before");
    s.public = Some(sa("203.0.113.7:7845"));
    assert_eq!(s.arrival(), sa("203.0.113.7:7845"));
    assert_eq!(
        kinds(&s),
        ["host 203.0.113.7:7845"],
        "the bound address is left out"
    );

    // STUN beside it: a mapping equal to the public address is offered once, a private one
    // (a STUN server inside the DNAT) not at all, and another public one is kept. So is a
    // public one the gateway maps.
    let servers = [
        sa("198.51.100.1:3478"),
        sa("198.51.100.2:3478"),
        sa("198.51.100.3:3478"),
    ];
    s.stun.servers = servers.to_vec();
    s.stun.mapped.insert(servers[0], sa("203.0.113.7:7845"));
    s.stun.mapped.insert(servers[1], sa("192.168.1.2:40000"));
    s.stun.mapped.insert(servers[2], sa("8.8.8.8:41000"));
    s.portmapped = Some(sa("198.18.0.9:7845"));
    assert_eq!(
        kinds(&s),
        ["host 203.0.113.7:7845", "srflx 8.8.8.8:41000"],
        "a benchmarking-range mapping is not public either"
    );
    s.portmapped = Some(sa("8.8.4.4:7845"));
    assert_eq!(
        kinds(&s),
        [
            "host 203.0.113.7:7845",
            "srflx 8.8.8.8:41000",
            "srflx 8.8.4.4:7845"
        ]
    );

    // Every SDP the node sends, offer or answer, names those and nothing derived from the
    // addresses left out: str0m writes no raddr of ours, and its foundations hash the base,
    // which is the public address.
    let mut rtc = s.new_rtc(Instant::now());
    let mut api = rtc.sdp_api();
    api.add_channel("nfx".into());
    let (offer, _) = api.apply().unwrap();
    let offer = offer.to_sdp_string();
    let (_, _, browser) = browser_offer();
    let answer = s
        .new_rtc(Instant::now())
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&browser).unwrap())
        .unwrap()
        .to_sdp_string();
    for sdp in [&offer, &answer] {
        let lines = candidate_lines(sdp);
        assert_eq!(lines.len(), 3, "{sdp}");
        assert!(lines[0].contains("203.0.113.7 7845 typ host"), "{sdp}");
        assert!(
            lines[1].contains("8.8.8.8 41000 typ srflx raddr 0.0.0.0"),
            "{sdp}"
        );
        assert!(
            lines[2].contains("8.8.4.4 7845 typ srflx raddr 0.0.0.0"),
            "{sdp}"
        );
        for private in ["10.0.0.28", "192.168.1.2", "198.18.0.9"] {
            assert!(!sdp.contains(private), "{private} in {sdp}");
        }
    }
    // The srflx candidates' base is the public address, as every datagram's arrival is
    // (Candidate's equality takes in the base).
    let srflx = |base: &str| Candidate::server_reflexive(sa("8.8.8.8:41000"), sa(base), "udp");
    assert_eq!(s.candidates()[1], srflx("203.0.113.7:7845").unwrap());
    assert_ne!(s.candidates()[1], srflx("10.0.0.28:7845").unwrap());

    // A host on a public address keeps it, beside the public address (as iroh's external
    // addresses keep a node's public direct ones).
    s.stun.servers.clear();
    s.portmapped = None;
    s.base = sa("8.8.4.4:7845");
    assert_eq!(kinds(&s), ["host 203.0.113.7:7845", "host 8.8.4.4:7845"]);
    s.base = sa("203.0.113.7:7845");
    assert_eq!(
        kinds(&s),
        ["host 203.0.113.7:7845"],
        "the same address once"
    );
}

#[tokio::test]
async fn behind_a_dnat_full_ice_connects_through_the_public_address_it_is_told() {
    use str0m::change::SdpAnswer;
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    // This node in a guest behind a DNAT: no STUN mapping (its STUN server would be itself,
    // through a hairpin) and no gateway to map a port. A browser behind a consistent NAT.
    let (node_local, node_public) = (sa("10.0.0.28:7845"), sa("203.0.113.11:7845"));
    let (web_local, web_public) = (sa("192.168.20.2:6000"), sa("203.0.113.12:6000"));
    let browser_rtc = || {
        let mut rtc = Rtc::builder().build(Instant::now());
        rtc.add_local_candidate(Candidate::host(web_local, "udp").unwrap());
        rtc.add_local_candidate(Candidate::server_reflexive(web_public, web_local, "udp").unwrap());
        rtc
    };
    // Negotiate as the node offers, both sides filtering what they check.
    let negotiate = |s: &State| {
        let mut node = s.new_rtc(Instant::now());
        let mut api = node.sdp_api();
        api.add_channel("nfx".into());
        let (offer, pending) = api.apply().unwrap();
        let offer = offer.to_sdp_string();
        let mut web = browser_rtc();
        let answer = web
            .sdp_api()
            .accept_offer(
                SdpOffer::from_sdp_string(&super::sdp::filter_candidates(&offer, web_local))
                    .unwrap(),
            )
            .unwrap()
            .to_sdp_string();
        node.sdp_api()
            .accept_answer(
                pending,
                SdpAnswer::from_sdp_string(&super::sdp::filter_candidates(&answer, s.base))
                    .unwrap(),
            )
            .unwrap();
        (node, web, offer)
    };
    let dnat = |rtc: Rtc, s: &State| Natted {
        arrives_as: s.arrival(),
        forwarded: true,
        ..Natted::new(rtc, node_local, node_public)
    };

    let mut s = state(16).await;
    s.base = node_local;
    s.public = Some(node_public);
    let (node, web, offer) = negotiate(&s);
    assert_eq!(candidate_lines(&offer).len(), 1, "{offer}");
    assert!(offer.contains("203.0.113.11 7845 typ host"), "{offer}");
    assert!(!offer.contains("10.0.0.28"), "{offer}");
    let mut a = dnat(node, &s);
    let mut b = Natted::new(web, web_local, web_public);
    assert!(
        punch(&mut a, &mut b),
        "the browser checks the public address, the DNAT forwards it, and the node answers"
    );

    // Control: the same node not told its public address offers only the bound one, which
    // the browser cannot reach; the node's own checks reach the browser's NAT from an address
    // its side never sent to, so they are dropped. No connection.
    s.public = None;
    let (node, web, offer) = negotiate(&s);
    assert!(offer.contains("10.0.0.28 7845 typ host"), "{offer}");
    let mut a = dnat(node, &s);
    let mut b = Natted::new(web, web_local, web_public);
    assert!(!punch(&mut a, &mut b));
}

// ---- STUN from Nostr (NFX-10 §1) -----------------------------------------------------------

/// The secret of the watched video's creator: `beacon(CREATOR, …)` is the creator's own beacon.
const CREATOR: u8 = 0x51;

/// The manifest address the STUN tests watch (the room's video, `SWARM`).
fn watched_a() -> String {
    let creator = nfx_proto::event::public_key_hex(&[CREATOR; 32]).unwrap();
    format!("38504:{creator}:nfx:mainnet:1:salt-flats-dusk")
}

/// A beacon for the watched video by seeder `k` (the creator when `k` is [`CREATOR`]), with an
/// `https` endpoint and, when `stun` is not empty, a `stun` endpoint naming it.
fn beacon(k: u8, stun: &[&str], created_at: u64) -> Event {
    use nfx_proto::beacon::{BeaconContent, Chunks, Endpoint};
    use nfx_proto::namespace::VideoAddr;
    let mut endpoints = vec![Endpoint::Https {
        url: "https://seed.example/nfx".into(),
        renditions: vec![],
    }];
    if !stun.is_empty() {
        endpoints.push(Endpoint::Stun {
            addrs: stun.iter().map(ToString::to_string).collect(),
        });
    }
    let content = BeaconContent {
        v: 1,
        video: VideoAddr::parse("nfx:mainnet:1:salt-flats-dusk").unwrap(),
        endpoints,
        skipped: vec![],
        chunks: Chunks::All,
        price_hint: 0,
        accepts_mints: vec![],
        free: true,
    };
    let tags = nfx_proto::beacon::tags(&watched_a(), created_at, 120).unwrap();
    Event::sign(
        &[k; 32],
        created_at,
        nfx_proto::KIND_BEACON,
        tags,
        content.to_content(),
    )
    .unwrap()
}

/// An announcement of `addr` for `network` by operator `k`: valid, and never read by the mesh.
fn announcement(k: u8, addr: &str, network: &str, created_at: u64) -> Event {
    let nets = [nfx_proto::namespace::Namespace::parse(network).unwrap()];
    let tags = nfx_proto::stun::tags(addr, &nets, created_at, 3600).unwrap();
    Event::sign(
        &[k; 32],
        created_at,
        nfx_proto::KIND_STUN_ANNOUNCEMENT,
        tags,
        String::new(),
    )
    .unwrap()
}

fn servers(s: &State) -> Vec<String> {
    s.stun.servers.iter().map(ToString::to_string).collect()
}

/// Only a beacon the video's creator signed names STUN servers the endpoint asks beside its
/// own (NFX-10 §1): global unicast, on a port of 1024 or above, of its family, at most 4, the
/// configured ones first. Strangers' beacons add none, however many keys name a server, and
/// announcements are not even read.
#[tokio::test]
async fn only_the_creator_s_beacon_names_the_stun_servers_it_asks() {
    let mut s = state(16).await;
    s.nostr_stun = Some(NostrStun::default());
    s.nostr_stun.as_mut().unwrap().watched.insert(watched_a());
    let now = unix_now();
    let (x, y) = ("1.1.1.1:3478", "1.0.0.1:3478");

    // Two keys that are not the creator's name a server, then a third: none is asked (keys
    // are free). Nor one that announcements name, the creator's own key's included.
    feed(&mut s, &beacon(1, &[y], now));
    feed(&mut s, &beacon(2, &[y], now));
    assert!(servers(&s).is_empty());
    feed(&mut s, &beacon(3, &[y], now));
    for k in [4, 5, CREATOR] {
        feed(&mut s, &announcement(k, y, "nfx:mainnet:1", now));
    }
    assert!(servers(&s).is_empty());
    // The creator's beacon names one: it is asked, at once.
    feed(&mut s, &beacon(CREATOR, &[x], now));
    assert_eq!(servers(&s), [x]);
    assert!(
        s.stun
            .pending
            .values()
            .any(|(server, _, _)| server.to_string() == x)
    );
    // Not even the creator's: a port below 1024, a private address (a beacon may name one;
    // NFX-10 §1 refuses it as a client), another family. Nor a beacon of a video not watched
    // (it is checked by its `a` before its signature).
    let refused = ["1.0.0.2:53", "10.0.0.1:3478", "[2606:4700::1111]:3478", x];
    feed(&mut s, &beacon(CREATOR, &refused, now + 1));
    assert_eq!(servers(&s), [x]);
    let mut other = beacon(CREATOR, &["8.8.8.8:3478"], now + 2);
    other.tags[1][1] = other.tags[1][1].replace("salt-flats-dusk", "other");
    feed(&mut s, &other);
    assert_eq!(servers(&s), [x]);
    // The creator's newer beacon without a `stun` endpoint withdraws what it named...
    feed(&mut s, &beacon(CREATOR, &[], now + 3));
    assert!(servers(&s).is_empty());
    // ...and its older beacon, replayed, changes nothing.
    feed(&mut s, &beacon(CREATOR, &[x], now - 5));
    assert!(servers(&s).is_empty());
    // At most 4 in all, the configured ones first.
    let own: SocketAddr = "9.9.9.9:3478".parse().unwrap();
    s.stun.configured = vec![own];
    let four = [
        "1.1.1.21:3478",
        "1.1.1.22:3478",
        "1.1.1.23:3478",
        "1.1.1.24:3478",
    ];
    feed(&mut s, &beacon(CREATOR, &four, now + 4));
    let got = servers(&s);
    assert_eq!(got, ["9.9.9.9:3478", four[0], four[1], four[2]]);
    assert_eq!(s.status.lock().unwrap().stun, got, "the status names them");

    // A key that is not the creator's holds at most NAMED_PER_KEY sources; a creator's beacon
    // is kept however many strangers' fill the table (there is one per video watched).
    let n = s.nostr_stun.as_mut().unwrap();
    let source = |addr: &str, creator: bool| super::Named {
        created_at: now,
        expiration: now + 60,
        heard: 0,
        addrs: vec![addr.to_owned()],
        creator,
    };
    let before = n.named.len();
    let mut kept = 0;
    for i in 0..20u8 {
        let a = format!("38504:k:nfx:mainnet:1:v{i}");
        if n.note(
            "k",
            a,
            source(&format!("1.0.0.{}:3478", 100 + i), false),
            now,
        ) {
            kept += 1;
        }
    }
    assert_eq!(kept, NAMED_PER_KEY);
    assert_eq!(n.named.len(), before + NAMED_PER_KEY);
    let mut i = 0u32;
    while n.named.len() < MAX_NAMED {
        let signer = format!("s{i}");
        n.note(
            &signer,
            "38504:x:nfx:mainnet:1:v".into(),
            source(y, false),
            now,
        );
        i += 1;
    }
    let late = source(y, false);
    assert!(!n.note("late", "38504:x:nfx:mainnet:1:v".into(), late, now));
    let theirs = source("1.0.0.9:3478", true);
    assert!(n.note("c", "38504:c:nfx:mainnet:1:w".into(), theirs, now));
    assert!(n.creator_named(now).contains(&"1.0.0.9:3478".to_owned()));
    // Strangers' sources never count as the creator's.
    assert!(!n.creator_named(now).contains(&y.to_owned()));
    // And what expires is no longer counted.
    assert!(
        !n.creator_named(now + 61)
            .contains(&"1.0.0.9:3478".to_owned())
    );
}

/// A mapping a server learnt over Nostr reports is offered only if it is global unicast: a
/// lying server cannot point peers at a private address. A configured server is trusted.
#[tokio::test]
async fn a_learnt_server_s_private_mapping_is_never_offered() {
    let mut s = state(16).await;
    let learnt: SocketAddr = "1.1.1.1:3478".parse().unwrap();
    let configured: SocketAddr = "127.0.0.1:3478".parse().unwrap();
    s.stun.configured = vec![configured];
    s.stun.servers = vec![configured, learnt];
    let respond = |s: &mut State, server: SocketAddr, mapped: [u8; 4], port: u16| {
        s.stun_send(server, 0, Instant::now());
        let (&tid, _) = s
            .stun
            .pending
            .iter()
            .find(|(_, (srv, _, _))| *srv == server)
            .unwrap();
        let mut resp = super::stun::binding_request(&tid).to_vec();
        resp[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
        resp[3] = 12;
        resp.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0, 1]);
        resp.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
        resp.extend(
            mapped
                .iter()
                .zip([0x21u8, 0x12, 0xa4, 0x42])
                .map(|(a, b)| a ^ b),
        );
        assert!(s.stun_response(&resp, server));
    };
    respond(&mut s, learnt, [192, 168, 1, 2], 40000);
    respond(&mut s, configured, [10, 0, 0, 7], 40001);
    let kinds: Vec<String> = s
        .candidates()
        .iter()
        .map(|c| format!("{} {}", c.kind(), c.addr()))
        .collect();
    assert_eq!(
        kinds,
        [
            format!("host {}", s.base),
            "srflx 10.0.0.7:40001".to_owned()
        ]
    );
    // Nor a documentation address, which routes nowhere.
    respond(&mut s, learnt, [203, 0, 113, 99], 40003);
    assert_eq!(s.candidates().len(), 2);
    // A global unicast one from the same learnt server is offered.
    respond(&mut s, learnt, [1, 1, 1, 99], 40002);
    assert!(
        s.candidates()
            .iter()
            .any(|c| c.addr() == "1.1.1.99:40002".parse::<SocketAddr>().unwrap())
    );
}

/// Forgetting a video stops reading its beacons and drops what they named, the creator's and
/// every seeder's.
#[tokio::test]
async fn forgetting_a_video_drops_the_stun_servers_its_beacons_named() {
    let mut s = state(16).await;
    s.nostr_stun = Some(NostrStun::default());
    s.control(Control::Beacons(watched_a())).await;
    assert!(
        s.nostr_stun
            .as_ref()
            .unwrap()
            .watched
            .contains(&watched_a())
    );
    let now = unix_now();
    feed(&mut s, &beacon(CREATOR, &["1.1.1.1:3478"], now));
    feed(&mut s, &beacon(2, &["1.0.0.1:3478"], now));
    assert_eq!(servers(&s), ["1.1.1.1:3478"]);
    assert_eq!(s.nostr_stun.as_ref().unwrap().named.len(), 2);
    s.control(Control::Forget {
        manifest_a: watched_a(),
        created_at: u64::MAX,
    })
    .await;
    let n = s.nostr_stun.as_ref().unwrap();
    assert!(n.watched.is_empty() && n.named.is_empty());
    assert!(servers(&s).is_empty());
    // Only that manifest's: another creator's video of the same video-id is still read.
    s.control(Control::Beacons(watched_a())).await;
    s.control(Control::Beacons(manifest_of('b'))).await;
    s.control(Control::Forget {
        manifest_a: watched_a(),
        created_at: u64::MAX,
    })
    .await;
    let n = s.nostr_stun.as_ref().unwrap();
    assert_eq!(n.watched.iter().collect::<Vec<_>>(), [&manifest_of('b')]);
}

/// The creator's first beacon heard may name no STUN server: it is kept until it expires, so
/// its older beacon, replayed, does not name one again. A beacon with more `stun` endpoints
/// than one counts at most 4 addresses.
#[tokio::test]
async fn a_withdrawal_heard_first_holds_and_a_beacon_names_at_most_four() {
    use nfx_proto::beacon::{BeaconContent, Chunks, Endpoint};
    use nfx_proto::namespace::VideoAddr;
    let mut s = state(16).await;
    s.nostr_stun = Some(NostrStun::default());
    s.nostr_stun.as_mut().unwrap().watched.insert(watched_a());
    let now = unix_now();
    feed(&mut s, &beacon(CREATOR, &[], now));
    feed(&mut s, &beacon(CREATOR, &["1.1.1.1:3478"], now - 5));
    assert!(servers(&s).is_empty());
    // Many endpoints in one beacon: the first 4 distinct addresses count, no more.
    let endpoints: Vec<Endpoint> = (0..6u8)
        .map(|i| Endpoint::Stun {
            addrs: vec![format!("1.1.1.{}:3478", i + 31)],
        })
        .collect();
    let content = BeaconContent {
        v: 1,
        video: VideoAddr::parse("nfx:mainnet:1:salt-flats-dusk").unwrap(),
        endpoints,
        skipped: vec![],
        chunks: Chunks::All,
        price_hint: 0,
        accepts_mints: vec![],
        free: true,
    };
    let tags = nfx_proto::beacon::tags(&watched_a(), now + 1, 120).unwrap();
    let many = Event::sign(
        &[CREATOR; 32],
        now + 1,
        nfx_proto::KIND_BEACON,
        tags,
        content.to_content(),
    )
    .unwrap();
    feed(&mut s, &many);
    let held = s.nostr_stun.as_mut().unwrap().creator_named(now);
    assert_eq!(held.len(), super::MAX_STUN_ADDRS, "{held:?}");
}

/// An offer from `peer` whose one candidate is at `candidate`.
fn offer_at(peer: &Session, candidate: &str, at: u64, nonce: u8) -> Event {
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(candidate.parse().unwrap(), "udp").unwrap());
    let mut api = rtc.sdp_api();
    api.add_channel("webtorrent".into());
    let (offer, _pending) = api.apply().unwrap();
    let me = Session::new(ME, [9; 16]).unwrap();
    peer.offer(
        &room(),
        me.pubkey(),
        &offer.to_sdp_string(),
        &[nonce; 32],
        at,
    )
    .unwrap()
}

/// A Binding success from `server` for the request pending to it, reporting `mapped`.
fn stun_reply(s: &mut State, server: SocketAddr, mapped: [u8; 4], port: u16) {
    let (&tid, _) = s
        .stun
        .pending
        .iter()
        .find(|(_, (srv, _, _))| *srv == server)
        .expect("a request to that server");
    let mut resp = super::stun::binding_request(&tid).to_vec();
    resp[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
    resp[3] = 12;
    resp.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0, 1]);
    resp.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
    resp.extend(
        mapped
            .iter()
            .zip([0x21u8, 0x12, 0xa4, 0x42])
            .map(|(a, b)| a ^ b),
    );
    assert!(s.stun_response(&resp, server));
}

fn asks(s: &State, server: SocketAddr) -> bool {
    s.stun.pending.values().any(|(a, _, _)| *a == server)
}

/// NFX-10 §1's fallback: with its own STUN silent, the node asks the server of a seeder's
/// beacon only at the address of a peer it is signaling with, never one an announcement
/// names (announcements are not even read); the mapping goes to that peer's connection only;
/// and its own server's mapping ends it.
#[tokio::test]
async fn own_stun_failing_falls_back_only_to_a_signaled_seeder_s_server() {
    let mut s = state(16).await;
    s.base = "192.168.1.5:40000".parse().unwrap();
    s.nostr_stun = Some(NostrStun::default());
    s.nostr_stun.as_mut().unwrap().watched.insert(watched_a());
    let own: SocketAddr = "9.9.9.9:3478".parse().unwrap();
    s.stun.configured = vec![own];
    s.stun.servers = vec![own];
    let now = unix_now();
    let key = room().pubkey().to_owned();
    let (seeder, announced): (SocketAddr, SocketAddr) = (
        "1.1.1.1:3478".parse().unwrap(),
        "8.8.8.8:3478".parse().unwrap(),
    );
    let (_, lo) = peers();

    // A seeder's beacon names one server, an operator announces another: neither is asked
    // beside its own (the seeder is not the creator).
    feed(&mut s, &beacon(1, &["1.1.1.1:3478"], now));
    feed(
        &mut s,
        &announcement(2, "8.8.8.8:3478", "nfx:mainnet:1", now),
    );
    assert_eq!(servers(&s), [own.to_string()]);

    // A peer at the announced server's address: an announcement is never taken.
    feed(&mut s, &offer_at(&lo[0], "8.8.8.8:50000", now, 1));
    assert!(s.fallback.servers.is_empty() && !asks(&s, announced));
    // A peer at another address: that seeder is not one it is signaling with.
    feed(&mut s, &offer_at(&lo[1], "1.0.0.1:50000", now, 2));
    assert!(s.fallback.servers.is_empty() && !asks(&s, seeder));

    // A peer at the beacon's address, but in a room of another video: not a seeder of this one.
    s.rooms.get_mut(&key).unwrap().video = "nfx:mainnet:1:another-video".into();
    feed(&mut s, &offer_at(&lo[2], "1.1.1.1:50000", now, 3));
    assert!(s.fallback.servers.is_empty() && !asks(&s, seeder));
    s.rooms.get_mut(&key).unwrap().video = "nfx:mainnet:1:salt-flats-dusk".into();

    // A peer at the beacon's address: asked at once, one server, counted in the status.
    s.select_fallback(Instant::now(), true);
    assert_eq!(s.fallback.servers.len(), 1);
    assert_eq!(s.fallback.servers[0].1, seeder);
    assert!(asks(&s, seeder));
    assert!(s.status.lock().unwrap().stun.contains(&seeder.to_string()));

    // Its mapping is for that peer's connection alone, never every SDP.
    stun_reply(&mut s, seeder, [1, 2, 3, 4], 41000);
    let mapping: SocketAddr = "1.2.3.4:41000".parse().unwrap();
    assert!(!s.candidates().iter().any(|c| c.addr() == mapping));
    assert_eq!(s.fallback_mappings(&key, lo[2].pubkey()), [mapping]);
    assert!(s.fallback_mappings(&key, lo[1].pubkey()).is_empty());
    assert!(s.no_mapping(), "a fallback's mapping is not its own");

    // The answer to that peer names the mapping, so the kinds a failed link is logged with
    // count it; an answer to another peer names the host alone.
    for l in &mut s.links {
        l.conn.dead = true;
    }
    feed(&mut s, &offer_at(&lo[2], "1.1.1.1:50000", now, 4));
    feed(&mut s, &offer_at(&lo[1], "1.0.0.1:50000", now, 5));
    let kinds = |peer: &str| {
        s.links
            .iter()
            .rev()
            .find(|l| l.conn.remote == peer)
            .map(|l| l.local_kinds.clone())
    };
    assert_eq!(kinds(lo[2].pubkey()).as_deref(), Some("host 1, srflx 1"));
    assert_eq!(kinds(lo[1].pubkey()).as_deref(), Some("host 1"));

    // A mapping from its own server ends the fallback, and what it reported.
    s.stun_send(own, 0, Instant::now());
    stun_reply(&mut s, own, [5, 6, 7, 8], 42000);
    assert!(s.fallback.servers.is_empty() && s.fallback.mapped.is_empty());
    assert!(s.fallback_mappings(&key, lo[2].pubkey()).is_empty());
}

/// The fallback keeps to 4 STUN servers in all, one per seeder, and stops asking a server
/// once no peer it signals with is at its address.
#[tokio::test]
async fn the_fallback_keeps_to_four_servers_and_to_peers_still_there() {
    let mut s = state(16).await;
    s.base = "192.168.1.5:40000".parse().unwrap();
    s.nostr_stun = Some(NostrStun::default());
    s.nostr_stun.as_mut().unwrap().watched.insert(watched_a());
    let own: Vec<SocketAddr> = ["9.9.9.9:3478", "9.9.9.10:3478"]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
    s.stun.configured.clone_from(&own);
    s.stun.servers.clone_from(&own);
    let now = unix_now();
    let (_, lo) = peers();
    // Three seeders, the first naming two servers at its address.
    feed(&mut s, &beacon(1, &["1.1.1.1:3478", "1.1.1.1:19302"], now));
    feed(&mut s, &beacon(2, &["1.0.0.1:3478"], now));
    feed(&mut s, &beacon(3, &["8.8.8.8:3478"], now));
    for (i, addr) in ["1.1.1.1:50000", "1.0.0.1:50000", "8.8.8.8:50000"]
        .iter()
        .enumerate()
    {
        let n = u8::try_from(i).unwrap();
        feed(&mut s, &offer_at(&lo[i], addr, now, n + 1));
    }
    let got: Vec<String> = s
        .fallback
        .servers
        .iter()
        .map(|(_, a)| a.to_string())
        .collect();
    assert_eq!(got.len(), 2, "two of its own, so two more: {got:?}");
    assert_eq!(got[0], "1.1.1.1:3478", "one per seeder");

    // The peers go: their links die and they hold no presence, so the servers are dropped.
    for l in &mut s.links {
        l.conn.dead = true;
    }
    s.select_fallback(Instant::now(), false);
    assert!(s.fallback.peers.is_empty() && s.fallback.servers.is_empty());
}

/// With no STUN server of its own, the node falls back too (NFX-10 §1): asking none, it has no
/// mapping once gathering ends, so a seeder's server at a signaled peer's address is asked.
/// The creator's server, asked and silent, leaves it so; its mapping ends the fallback.
#[tokio::test]
async fn with_no_stun_server_of_its_own_it_falls_back_too() {
    let mut s = state(16).await;
    s.base = "192.168.1.5:40000".parse().unwrap();
    s.nostr_stun = Some(NostrStun::default());
    s.nostr_stun.as_mut().unwrap().watched.insert(watched_a());
    let now = unix_now();
    let (seeder, creator): (SocketAddr, SocketAddr) = (
        "1.1.1.1:3478".parse().unwrap(),
        "1.0.0.1:3478".parse().unwrap(),
    );
    let (_, lo) = peers();
    assert!(s.no_mapping(), "no server at all, and gathering has ended");

    // A seeder's beacon is not asked beside nothing; at a signaled peer's address it is.
    feed(&mut s, &beacon(1, &["1.1.1.1:3478"], now));
    assert!(servers(&s).is_empty());
    feed(&mut s, &offer_at(&lo[0], "1.1.1.1:50000", now, 1));
    let got: Vec<SocketAddr> = s.fallback.servers.iter().map(|(_, a)| *a).collect();
    assert_eq!(got, [seeder]);
    assert!(asks(&s, seeder));

    // The creator names a server: asked beside it, and while it is silent the fallback holds.
    feed(&mut s, &beacon(CREATOR, &["1.0.0.1:3478"], now));
    assert_eq!(servers(&s), [creator.to_string()]);
    assert!(asks(&s, creator));
    assert_eq!(s.fallback.servers.len(), 1);
    assert!(s.no_mapping());

    // The creator's server reports a mapping: the fallback ends.
    stun_reply(&mut s, creator, [5, 6, 7, 8], 42000);
    assert!(!s.no_mapping());
    assert!(s.fallback.servers.is_empty() && s.fallback.mapped.is_empty());
}

/// A video room tells every newcomer it is here, out of turn, whatever the newcomer's key (a
/// node never offers there), and never sends two presences in it within 10 s: one due sooner
/// waits (NFX-10 §6.9).
#[tokio::test]
async fn a_video_room_tells_a_newcomer_and_keeps_its_presence_10_s_apart() {
    let mut s = state(16).await;
    let manifest_a = format!("38504:{}:nfx:mainnet:1:salt-flats-dusk", "a".repeat(64));
    let video = Room::derive(&signal::video_room_id(&manifest_a).unwrap());
    let key = video.pubkey().to_owned();
    s.rooms.insert(
        key.clone(),
        RoomState {
            room: video.clone(),
            swarm: Swarm {
                segments: vec![],
                loaded: vec![],
            },
            presence: PresenceBook::default(),
            seen: SeenIds::default(),
            limiter: SenderLimiter::default(),
            backoff: OfferBackoff::default(),
            last_connect: None,
            presence_due: None,
            video: "nfx:mainnet:1:salt-flats-dusk".into(),
            kind: RoomKind::Video { manifest_a },
            files: VideoFiles::default(),
            owners: Vec::new(),
        },
    );
    let (hi, lo) = peers();
    let now = unix_now();
    let sent = s.sent.len();
    feed(&mut s, &hi[0].connect(&video, now).unwrap());
    assert!(s.links.is_empty(), "it never offers in a video room");
    assert_eq!(s.sent.len(), sent + 1, "a higher key is told too");
    let told = s.sent.last().unwrap();
    assert_eq!(tag(told, "t"), Some("connect"));
    assert_eq!(tag(told, "P"), Some(key.as_str()));
    feed(&mut s, &lo[0].connect(&video, now).unwrap());
    assert_eq!(s.sent.len(), sent + 1, "never two presences within 10 s");
    let r = &s.rooms[&key];
    let (Some(last), Some(due)) = (r.last_connect, r.presence_due) else {
        panic!("the second newcomer's presence is deferred, not dropped")
    };
    assert_eq!(due, last + PRESENCE_MIN_GAP);
}

/// One video's served hash list: a playlist and its init, under the video `video`.
fn served_list(video: &str, init: &str) -> (String, VideoFiles) {
    let sha = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
    let init_sha = sha(init.as_bytes());
    let playlist = sha(format!("playlist of {init}").as_bytes());
    let file = |name: &str, role: &str, sha: &str| serde_json::json!({"name": name, "role": role, "sha256": sha, "size": 1});
    let list: nfx_proto::hashlist::HashList = serde_json::from_value(serde_json::json!({
        "v": 1,
        "video": video,
        "files": [file("a.m3u8", "playlist", &playlist), file("ia.mp4", "init", &init_sha)],
        "renditions": [
            {"id": "a", "playlist": "a.m3u8", "bandwidth": 1, "codecs": "x", "resolution": "1x1"},
        ],
    }))
    .unwrap();
    let root = sha(&serde_json::to_vec(&list).unwrap());
    let mut files = VideoFiles::default();
    files.insert(root, Arc::new(list));
    (init_sha, files)
}

/// A stream room names no creator (NFX-10 §2): its file channels serve the one creator's
/// video of its `<namespace>:<video-id>`, and nothing when the node serves that video-id for
/// two creators (§6.10); a video room still serves each.
#[test]
fn a_stream_room_two_creators_share_answers_nothing() {
    let video = "nfx:mainnet:1:salt-flats-dusk";
    let (init_a, files_a) = served_list(video, "creator a's init");
    let (init_b, files_b) = served_list(video, "creator b's init");
    let (init_c, files_c) = served_list("nfx:mainnet:1:another", "another video's init");
    let a = format!("38504:{}:{video}", "a".repeat(64));
    let b = format!("38504:{}:{video}", "b".repeat(64));
    let c = format!("38504:{}:nfx:mainnet:1:another", "a".repeat(64));

    let mut served = HashMap::from([(a.clone(), files_a), (c, files_c)]);
    let one = stream_room_files(&served, video);
    assert!(one.answers());
    assert!(one.servable(&init_a), "the one creator's video");
    assert!(
        !one.servable(&init_c),
        "another video-id of the same creator"
    );

    served.insert(b, files_b);
    let two = stream_room_files(&served, video);
    assert!(!two.answers(), "two creators share the room");
    assert!(!two.servable(&init_a) && !two.servable(&init_b));
    assert!(
        served[&a].servable(&init_a),
        "the video room still serves it"
    );
    assert!(stream_room_files(&served, "nfx:mainnet:1:another").answers());
}

/// A room joined with nothing served in it yet.
fn room_state(room: Room, video: &str, kind: RoomKind) -> RoomState {
    RoomState {
        room,
        swarm: Swarm {
            segments: vec![],
            loaded: vec![],
        },
        presence: PresenceBook::default(),
        seen: SeenIds::default(),
        limiter: SenderLimiter::default(),
        backoff: OfferBackoff::default(),
        last_connect: None,
        presence_due: None,
        video: video.into(),
        kind,
        files: VideoFiles::default(),
        owners: Vec::new(),
    }
}

/// A hash list of the room's video, `tag`'s: one rendition (`720p`), whose playlist, init and
/// two segments go into `store`, but for the segments `skip` names. Its root, the list, and
/// each segment's bytes.
fn stored_list(
    store: &dyn ContentStore,
    tag: &str,
    skip: &[usize],
) -> (String, Arc<nfx_proto::hashlist::HashList>, Vec<Vec<u8>>) {
    let sha = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
    let init = format!("{tag}'s init").into_bytes();
    let segs: Vec<Vec<u8>> = (0..2)
        .map(|i| format!("{tag}'s segment {i}").into_bytes())
        .collect();
    let mut playlist = format!("#EXTM3U\n#EXT-X-MAP:URI=\"{}.mp4\"\n", sha(&init));
    for seg in &segs {
        playlist.push_str(&format!("#EXTINF:2.0,\n{}.m4s\n", sha(seg)));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    store.put(playlist.as_bytes()).unwrap();
    store.put(&init).unwrap();
    for (i, seg) in segs.iter().enumerate() {
        if !skip.contains(&i) {
            store.put(seg).unwrap();
        }
    }
    let file = |name: &str, role: &str, b: &[u8]| serde_json::json!({"name": name, "role": role, "sha256": sha(b), "size": b.len()});
    let list: nfx_proto::hashlist::HashList = serde_json::from_value(serde_json::json!({
        "v": 1,
        "video": "nfx:mainnet:1:salt-flats-dusk",
        "files": [
            file("720p.m3u8", "playlist", playlist.as_bytes()), file("i.mp4", "init", &init),
            file("s0.m4s", "segment", &segs[0]), file("s1.m4s", "segment", &segs[1]),
        ],
        "renditions": [
            {"id": "720p", "playlist": "720p.m3u8", "bandwidth": 1, "codecs": "x", "resolution": "1x1"},
        ],
    }))
    .unwrap();
    let root = store.put(&serde_json::to_vec(&list).unwrap()).unwrap();
    (root, Arc::new(list), segs)
}

/// `list` is answered from what the store held at the last count (NFX-10 §6.10): counted when
/// the hash list is served and at each refresh, never when a channel asks, so a request costs
/// no look per segment.
#[tokio::test]
async fn a_list_is_answered_from_the_last_count() {
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let (root, list, segs) = stored_list(&*store, "a", &[1]);
    let r = rev(&owner(), 1, &root);
    s.control(Control::Serve(vec![stream_spec("720p", &r)]))
        .await;
    s.control(Control::ServeFiles { revision: r, list }).await;
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    let stream = room().pubkey().to_owned();
    let have = |s: &State, key: &str| s.rooms[key].files.have(&root, &*store).unwrap();
    assert_eq!(have(&s, &video).part, [0], "counted when served");
    assert_eq!(
        have(&s, &stream).part,
        [0],
        "the stream room's channels too"
    );
    store.put(&segs[1]).unwrap();
    assert_eq!(have(&s, &video).part, [0], "not counted when asked");
    s.refresh_haves();
    assert_eq!(have(&s, &video).whole, [0], "counted at the refresh");
    assert_eq!(have(&s, &stream).whole, [0]);
    s.control(Control::ForgetFiles {
        manifest_a: owner(),
        created_at: 1,
    })
    .await;
    assert!(s.holdings.is_empty(), "no longer served, no longer counted");
}

/// Two creators' videos of one video-id and rendition id share a stream room (NFX-10 §2): it
/// stays while either is served, serving the segments of the one served last that still is,
/// and the other's video room stays beside it (§6.9).
#[tokio::test]
async fn a_stream_room_two_creators_share_stays_while_either_is_served() {
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let (a, b) = (manifest_of('a'), manifest_of('b'));
    let sha = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
    let (seg_a, seg_b) = (sha(b"a's segment"), sha(b"b's segment"));
    let (root_a, list_a, _) = stored_list(&*store, "a", &[]);
    let (root_b, list_b, _) = stored_list(&*store, "b", &[]);
    let (ra, rb) = (rev(&a, 1, &root_a), rev(&b, 1, &root_b));
    let spec = |owner: &Revision, segment: &str| RoomSpec {
        segments: vec![segment.to_owned()],
        ..stream_spec("720p", owner)
    };
    s.control(Control::Serve(vec![spec(&rb, &seg_b)])).await;
    s.control(Control::Serve(vec![spec(&ra, &seg_a)])).await;
    for (revision, list) in [(ra, list_a), (rb, list_b)] {
        s.control(Control::ServeFiles { revision, list }).await;
    }
    let video_room = |m: &str| Room::video(m).unwrap().pubkey().to_owned();
    let stream = room().pubkey().to_owned();
    assert_eq!(
        s.rooms[&stream].swarm.segments,
        [seg_a],
        "the one served last"
    );
    assert!(!s.rooms[&stream].files.answers(), "two creators: silent");
    assert!(s.rooms.contains_key(&video_room(&a)) && s.rooms.contains_key(&video_room(&b)));

    // The daemon's `forget_swarms`: one `Forget`, a's files and rooms.
    s.control(Control::Forget {
        manifest_a: a.clone(),
        created_at: 1,
    })
    .await;
    assert!(!s.rooms.contains_key(&video_room(&a)));
    assert!(
        s.rooms.contains_key(&video_room(&b)),
        "b's video room stays"
    );
    let r = &s.rooms[&stream];
    assert_eq!(
        r.swarm.segments,
        [seg_b],
        "b still needs it: b's segments now"
    );
    assert!(r.files.answers(), "one creator again: it answers");

    // Then b: nothing is left.
    s.control(Control::Forget {
        manifest_a: b,
        created_at: 1,
    })
    .await;
    assert!(s.rooms.is_empty());
}

/// At [`MAX_ROOMS`] a stream room joins none, and a video room waits: it joins once a room is
/// left, beside a stream room of its video (NFX-10 §6.9), and waits no more once its manifest is
/// forgotten.
#[tokio::test]
async fn a_video_room_waits_for_a_free_slot() {
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    // Another video's stream room, by the manifest returned.
    let fill = |s: &mut State, i: usize| {
        let video = format!("nfx:mainnet:1:filler-{i}");
        let room = Room::derive(&format!("nfx/1/web/{video}/720p"));
        let manifest_a = format!("38504:{}:{video}", "f".repeat(64));
        let mut r = room_state(room.clone(), &video, RoomKind::Stream);
        r.owners.push((rev(&manifest_a, 1, ""), vec![]));
        s.rooms.insert(room.pubkey().to_owned(), r);
        manifest_a
    };
    let mut fillers: Vec<String> = (1..MAX_ROOMS).map(|i| fill(&mut s, i)).collect();
    assert_eq!(s.rooms.len(), MAX_ROOMS);
    s.control(Control::Serve(vec![RoomSpec {
        room: Room::derive("nfx/1/web/nfx:mainnet:1:one-too-many/720p"),
        segments: vec![],
        video: "nfx:mainnet:1:one-too-many".into(),
        kind: RoomKind::Stream,
        owner: rev(
            &manifest_of('c').replace("salt-flats-dusk", "one-too-many"),
            1,
            "",
        ),
    }]))
    .await;
    assert!(
        s.rooms.len() == MAX_ROOMS && s.waiting.is_empty(),
        "a stream room past the cap joins none"
    );
    let (root, list, _) = stored_list(&*store, "a", &[]);
    let serve = |created_at, list| Control::ServeFiles {
        revision: rev(&owner(), created_at, &root),
        list,
    };
    let forget_files = |created_at| Control::ForgetFiles {
        manifest_a: owner(),
        created_at,
    };
    s.control(serve(1, list.clone())).await;
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    assert!(!s.rooms.contains_key(&video), "no slot");
    assert_eq!(s.waiting.len(), 1, "it waits");

    // Another video's room is left: the video room joins in its slot.
    s.control(Control::Forget {
        manifest_a: fillers.pop().unwrap(),
        created_at: 1,
    })
    .await;
    assert!(s.rooms.contains_key(&video), "joined");
    assert!(s.waiting.is_empty());
    assert_eq!(s.rooms.len(), MAX_ROOMS);

    // Forgotten while it waits, it never joins. (Served again: a later revision, as a
    // withdrawn one is never served again.)
    s.control(forget_files(1)).await;
    fill(&mut s, 0);
    s.control(serve(2, list)).await;
    assert_eq!(s.waiting.len(), 1, "it waits again");
    s.control(forget_files(2)).await;
    assert!(s.waiting.is_empty(), "no longer");
    s.control(Control::Forget {
        manifest_a: fillers.pop().unwrap(),
        created_at: 1,
    })
    .await;
    assert!(!s.rooms.contains_key(&video));
    assert_eq!(s.rooms.len(), MAX_ROOMS - 1);
}

/// At [`MAX_ROOMS`] a later revision B registers its start-up files with its stream room
/// refused, beside revision A's video room. A deletion that withdraws A but not B takes A's last
/// stream room, and the video room with it (NFX-10 §6.9); B's files are still served, so the
/// video room waits, and joins again beside a stream room of its video once one joins.
#[tokio::test]
async fn a_video_room_whose_files_outlive_its_stream_rooms_waits_to_join_again() {
    // The room's 720p stream room, served for nothing yet, and other videos' up to the cap but 2.
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    for i in 0..MAX_ROOMS - 2 {
        let video = format!("nfx:mainnet:1:filler-{i}");
        let room = Room::derive(&format!("nfx/1/web/{video}/720p"));
        s.rooms.insert(
            room.pubkey().to_owned(),
            room_state(room, &video, RoomKind::Stream),
        );
    }
    let (root_a, list_a) = stored_renditions(&*store, "A", &["720p"]);
    let (root_b, list_b) = stored_renditions(&*store, "B", &["1080p"]);
    let (ra, rb) = (rev(&owner(), 100, &root_a), rev(&owner(), 200, &root_b));
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    s.control(Control::Serve(vec![stream_spec("720p", &ra)]))
        .await;
    s.control(Control::ServeFiles {
        revision: ra,
        list: list_a,
    })
    .await;
    assert!(s.rooms.contains_key(&video));
    assert_eq!(s.rooms.len(), MAX_ROOMS);
    // B: its stream room refused at the cap, its files served in the video room.
    s.control(Control::Serve(vec![stream_spec("1080p", &rb)]))
        .await;
    s.control(Control::ServeFiles {
        revision: rb.clone(),
        list: list_b,
    })
    .await;
    assert!(!s.rooms.contains_key(&stream_key("1080p")), "refused");
    assert!(s.rooms[&video].files.has_list(&root_b));

    // A deleted, B not: A's stream room goes, and the video room with it; it waits.
    s.control(Control::Forget {
        manifest_a: owner(),
        created_at: 100,
    })
    .await;
    assert!(!s.rooms.contains_key(&stream_key("720p")));
    assert!(!s.rooms.contains_key(&video), "no stream room of its video");
    assert_eq!(s.file_revisions, std::slice::from_ref(&rb));
    let kind = RoomKind::Video {
        manifest_a: owner(),
    };
    let waits = |s: &State| s.waiting.iter().filter(|w| w.kind == kind).count();
    assert_eq!(waits(&s), 1, "B's files are served: it waits");

    // A stream room of its video joins (here another creator's, NFX-10 §2): so does it.
    let other = rev(&manifest_of('c'), 1, "c's root");
    s.control(Control::Serve(vec![stream_spec("720p", &other)]))
        .await;
    assert!(s.rooms.contains_key(&stream_key("720p")));
    assert!(s.rooms.contains_key(&video), "joined again");
    assert_eq!(waits(&s), 0);
    assert!(s.rooms[&video].files.has_list(&root_b));
}

/// A hash list of the room's video, `tag`'s, with a rendition of each id in `ids` (its
/// playlist, init and one segment), every file of it in `store`. Its root and the list.
fn stored_renditions(
    store: &dyn ContentStore,
    tag: &str,
    ids: &[&str],
) -> (String, Arc<nfx_proto::hashlist::HashList>) {
    let sha = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
    let (mut files, mut renditions) = (Vec::new(), Vec::new());
    for id in ids {
        let init = format!("{tag}'s {id} init").into_bytes();
        let seg = format!("{tag}'s {id} segment").into_bytes();
        let playlist = format!(
            "#EXTM3U\n#EXT-X-MAP:URI=\"{}.mp4\"\n#EXTINF:2.0,\n{}.m4s\n#EXT-X-ENDLIST\n",
            sha(&init),
            sha(&seg)
        );
        for (name, role, b) in [
            (format!("{id}.m3u8"), "playlist", playlist.as_bytes()),
            (format!("{id}.mp4"), "init", init.as_slice()),
            (format!("{id}.m4s"), "segment", seg.as_slice()),
        ] {
            store.put(b).unwrap();
            files.push(
                serde_json::json!({"name": name, "role": role, "sha256": sha(b), "size": b.len()}),
            );
        }
        renditions.push(serde_json::json!({"id": id, "playlist": format!("{id}.m3u8"), "bandwidth": 1, "codecs": "x", "resolution": "1x1"}));
    }
    let list: nfx_proto::hashlist::HashList = serde_json::from_value(serde_json::json!({
        "v": 1,
        "video": "nfx:mainnet:1:salt-flats-dusk",
        "files": files,
        "renditions": renditions,
    }))
    .unwrap();
    let root = store.put(&serde_json::to_vec(&list).unwrap()).unwrap();
    (root, Arc::new(list))
}

/// The room's video's stream room of rendition `id`.
fn stream_key(id: &str) -> String {
    Room::derive(&format!("nfx/1/web/nfx:mainnet:1:salt-flats-dusk/{id}"))
        .pubkey()
        .to_owned()
}

/// A `have` names only the renditions the node serves in a stream room (NFX-10 §6.10): one the
/// store holds whole but left out (`--seed <a>#720p`) or refused at [`MAX_ROOMS`] has no room,
/// and one whose room serves another hash list's segments is not this list's to name. The
/// hash list itself is served whole, so its root still verifies.
#[tokio::test]
async fn a_have_names_only_the_renditions_served_in_a_stream_room() {
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let (root, list) = stored_renditions(&*store, "a", &["720p", "1080p"]);
    let served = rev(&owner(), 1, &root);
    // `--seed <a>#720p`: only 720p's room is joined.
    s.control(Control::Serve(vec![stream_spec("720p", &served)]))
        .await;
    s.control(Control::ServeFiles {
        revision: served.clone(),
        list,
    })
    .await;
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    let have = |s: &State| {
        let h = s.rooms[&video].files.have(&root, &*store).unwrap();
        (h.whole, h.part)
    };
    assert_eq!(have(&s), (vec![0], vec![]), "1080p held whole, not served");
    assert!(s.rooms[&video].files.servable(&root), "the list is served");
    let in_stream_room = |s: &State| {
        s.rooms[&stream_key("720p")]
            .files
            .have(&root, &*store)
            .unwrap()
            .whole
    };
    assert_eq!(in_stream_room(&s), [0], "its stream room's channels too");

    // At the room cap, 1080p's room is refused: still not named.
    let fillers: Vec<String> = (s.rooms.len()..MAX_ROOMS)
        .map(|i| {
            let video = format!("nfx:mainnet:1:filler-{i}");
            let room = Room::derive(&format!("nfx/1/web/{video}/720p"));
            let key = room.pubkey().to_owned();
            s.rooms
                .insert(key.clone(), room_state(room, &video, RoomKind::Stream));
            key
        })
        .collect();
    s.control(Control::Serve(vec![stream_spec("1080p", &served)]))
        .await;
    assert!(!s.rooms.contains_key(&stream_key("1080p")), "refused");
    assert_eq!(have(&s), (vec![0], vec![]));
    for k in &fillers {
        s.rooms.remove(k);
    }

    // Its room joined: named at once.
    s.control(Control::Serve(vec![stream_spec("1080p", &served)]))
        .await;
    assert_eq!(have(&s), (vec![0, 1], vec![]));
    assert_eq!(in_stream_room(&s), [0, 1]);
    // Another hash list's segments served there last: not this list's to name, until that one
    // is forgotten.
    let other = rev(&manifest_of('b'), 1, "another root");
    s.control(Control::Serve(vec![stream_spec("1080p", &other)]))
        .await;
    assert_eq!(have(&s), (vec![0], vec![]));
    s.control(Control::Forget {
        manifest_a: manifest_of('b'),
        created_at: 1,
    })
    .await;
    assert_eq!(have(&s), (vec![0, 1], vec![]));
}

/// A stream room turned silent (a second creator's video of its video-id served, NFX-10
/// §6.10) closes the file channels whose `hello` said they answer: a `hello` is sent once, so
/// nothing else would tell the peer. A file answer queued there goes with the channel. Each
/// connection's segment channel stays, and so do a file channel opened silent and one in
/// another room.
#[tokio::test]
async fn a_stream_room_turned_silent_closes_the_file_channels_that_answered() {
    use str0m::channel::ChannelConfig;
    let (hi, _) = peers();
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let other = Room::derive("nfx/1/web/nfx:mainnet:1:another-video/720p");
    s.rooms.insert(
        other.pubkey().to_owned(),
        room_state(
            other.clone(),
            "nfx:mainnet:1:another-video",
            RoomKind::Stream,
        ),
    );
    let now = unix_now();
    feed(&mut s, &hi[0].connect(&room(), now).unwrap());
    feed(&mut s, &hi[1].connect(&room(), now).unwrap());
    feed(&mut s, &hi[2].connect(&other, now).unwrap());
    let rooms: Vec<&str> = s.links.iter().map(|l| l.conn.swarm.as_str()).collect();
    assert_eq!(rooms, [room().pubkey(), room().pubkey(), other.pubkey()]);
    // Open: a segment channel each, and a file channel, the second's opened silent.
    for (l, answers) in s.links.iter_mut().zip([true, false, true]) {
        let mut api = l.conn.rtc.direct_api();
        let config = |label: &str| ChannelConfig {
            label: label.into(),
            ..Default::default()
        };
        let segments = api.create_data_channel(config("segments"));
        let files = api.create_data_channel(config(nfx_proto::file_channel::LABEL));
        l.conn.channel = Some(segments);
        l.conn.files = Some(FileChan::new(files, Instant::now(), 65_536, answers));
        l.opened = true;
    }
    let (root_a, list_a, _) = stored_list(&*store, "a", &[]);
    let (root_b, list_b, _) = stored_list(&*store, "b", &[]);

    // One creator's files: the room answers, and every channel stays.
    s.control(Control::ServeFiles {
        revision: rev(&manifest_of('a'), 1, &root_a),
        list: list_a,
    })
    .await;
    assert!(s.rooms[room().pubkey()].files.answers());
    assert!(s.links.iter().all(|l| l.conn.files.is_some()));
    // The channel that answers has a's init asked, its answer queued and not yet written.
    {
        use nfx_proto::file_channel::{self as fc, Message};
        let State {
            links,
            rooms,
            uploader,
            ..
        } = &mut s;
        let files = &rooms[room().pubkey()].files;
        let store = &*uploader.store;
        let f = links[0].conn.files.as_mut().unwrap();
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::Get {
                req: 1,
                sha: nfx_proto::sha256(b"a's init"),
            },
        ] {
            let read = f.read(
                &m.encode().unwrap(),
                files,
                store,
                Instant::now(),
                &mut || true,
                &mut || true,
            );
            assert_eq!(read, crate::file_serve::Verdict::Fine);
        }
        f.refill(0, usize::MAX, files, store, &mut |h| {
            store.get(h).ok().map(bytes::Bytes::from)
        });
        assert!(f.out.iter().any(|(r, _)| *r == Some(1)), "a's init queued");
    }

    // A second creator's: silent. The channel that said it answers closes, with the answer it
    // had queued (no `missing` comes: the requester drops what it got, §6.10), and only it.
    s.control(Control::ServeFiles {
        revision: rev(&manifest_of('b'), 1, &root_b),
        list: list_b,
    })
    .await;
    assert!(!s.rooms[room().pubkey()].files.answers());
    let open: Vec<bool> = s.links.iter().map(|l| l.conn.files.is_some()).collect();
    assert_eq!(open, [false, true, true]);
    assert!(
        s.links
            .iter()
            .all(|l| l.conn.channel.is_some() && !l.conn.dead),
        "the segment channels stay"
    );
    assert_eq!(
        s.links[1].conn.files.as_ref().unwrap().out.len(),
        1,
        "its one `hello`, no second"
    );
    // Again: nothing more closes.
    s.refresh_files();
    let open: Vec<bool> = s.links.iter().map(|l| l.conn.files.is_some()).collect();
    assert_eq!(open, [false, true, true]);
}

/// A deletion withdraws every revision at its address up to its own `created_at`, and a later
/// revision republishes the video (NFX-02 §6). Forgetting revision A (the daemon's
/// `forget_swarms`, after a deletion of A) leaves revision B, published later at the same
/// address, served: its stream rooms, a rendition id it shares with A's included, its video
/// room, and its start-up files; and a revision C that shares B's hash list keeps it when B is
/// forgotten.
#[tokio::test]
async fn forgetting_a_revision_never_withdraws_a_later_one() {
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    let (root_a, list_a) = stored_renditions(&*store, "A", &["720p", "1080p"]);
    let (root_b, list_b) = stored_renditions(&*store, "B", &["720p", "480p"]);
    let (ra, rb) = (rev(&owner(), 100, &root_a), rev(&owner(), 200, &root_b));
    let rc = rev(&owner(), 300, &root_b);
    for (r, list, ids) in [
        (&ra, list_a, ["720p", "1080p"]),
        (&rb, list_b.clone(), ["720p", "480p"]),
    ] {
        let specs = ids.iter().map(|id| stream_spec(id, r)).collect();
        s.control(Control::Serve(specs)).await;
        s.control(Control::ServeFiles {
            revision: r.clone(),
            list,
        })
        .await;
    }
    for id in ["720p", "1080p", "480p"] {
        assert!(s.rooms.contains_key(&stream_key(id)), "{id}");
    }
    // The daemon's `forget_swarms`: one `Forget`, the files and the rooms.
    let forget = |created_at| Control::Forget {
        manifest_a: owner(),
        created_at,
    };

    // A deleted (by a deletion dated between A and B): A is withdrawn, B stays.
    s.control(forget(100)).await;
    assert!(!s.rooms.contains_key(&stream_key("1080p")), "A's alone");
    let owners = |s: &State, id: &str| -> Vec<Revision> {
        s.rooms[&stream_key(id)]
            .owners
            .iter()
            .map(|(o, _)| o.clone())
            .collect()
    };
    assert_eq!(owners(&s, "720p"), std::slice::from_ref(&rb), "B's still");
    assert_eq!(owners(&s, "480p"), std::slice::from_ref(&rb));
    assert!(s.rooms.contains_key(&video), "B's video room stays");
    let files = &s.rooms[&video].files;
    assert!(files.has_list(&root_b) && !files.has_list(&root_a));
    assert_eq!(files.have(&root_b, &*store).unwrap().whole, [0, 1]);
    assert_eq!(s.holdings.keys().collect::<Vec<_>>(), [&root_b]);

    // C, B's hash list with new metadata: B withdrawn, C keeps every room and the list.
    s.control(Control::Serve(vec![
        stream_spec("720p", &rc),
        stream_spec("480p", &rc),
    ]))
    .await;
    s.control(Control::ServeFiles {
        revision: rc.clone(),
        list: list_b,
    })
    .await;
    s.control(forget(200)).await;
    assert_eq!(owners(&s, "720p"), std::slice::from_ref(&rc));
    assert_eq!(owners(&s, "480p"), [rc]);
    assert!(s.rooms[&video].files.has_list(&root_b), "C's list too");
    assert_eq!(s.holdings.keys().collect::<Vec<_>>(), [&root_b]);

    // C withdrawn: nothing is left.
    s.control(forget(300)).await;
    assert!(s.rooms.is_empty());
    assert!(s.files.is_empty() && s.file_revisions.is_empty() && s.holdings.is_empty());
}

/// A revision the node let go of ([`Control::Release`]) goes as one a deletion withdrew, and alone:
/// another revision of the address stays served, in the rooms the two shared. Nothing is noted
/// against it: admitted again, it is served again. With no root named, every revision goes.
#[tokio::test]
async fn a_released_revision_goes_alone_and_is_served_again_when_admitted_again() {
    let mut s = state(16).await;
    s.rooms.clear();
    let store = s.uploader.store.clone();
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    let (root_a, list_a) = stored_renditions(&*store, "A", &["720p", "1080p"]);
    let (root_b, list_b) = stored_renditions(&*store, "B", &["720p", "480p"]);
    let (ra, rb) = (rev(&owner(), 100, &root_a), rev(&owner(), 200, &root_b));
    let serve = |r: &Revision, list: &Arc<nfx_proto::hashlist::HashList>, ids: &[&str]| {
        [
            Control::Serve(ids.iter().map(|id| stream_spec(id, r)).collect()),
            Control::ServeFiles {
                revision: r.clone(),
                list: list.clone(),
            },
        ]
    };
    for c in serve(&ra, &list_a, &["720p", "1080p"])
        .into_iter()
        .chain(serve(&rb, &list_b, &["720p", "480p"]))
    {
        s.control(c).await;
    }
    let release = |root: Option<&str>| Control::Release {
        manifest_a: owner(),
        root: root.map(str::to_owned),
        applied: None,
    };

    // A, the earlier one, let go of: B stays, alone, in the room they shared.
    s.control(release(Some(&root_a))).await;
    assert!(!s.has_stream_room(&ra));
    assert!(!s.rooms.contains_key(&stream_key("1080p")), "A's alone");
    let owners: Vec<Revision> = s.rooms[&stream_key("720p")]
        .owners
        .iter()
        .map(|(o, _)| o.clone())
        .collect();
    assert_eq!(owners, std::slice::from_ref(&rb));
    assert!(s.rooms[&video].files.has_list(&root_b) && !s.rooms[&video].files.has_list(&root_a));
    assert_eq!(s.file_revisions, std::slice::from_ref(&rb));

    // A admitted again: served again, nothing held against it.
    for c in serve(&ra, &list_a, &["1080p"]) {
        s.control(c).await;
    }
    assert!(s.has_stream_room(&ra));
    assert!(s.file_revisions.contains(&ra));

    // Every revision let go of: nothing is left, and B could come back too.
    s.control(release(None)).await;
    assert!(s.rooms.is_empty() && s.waiting.is_empty());
    assert!(s.files.is_empty() && s.file_revisions.is_empty() && s.holdings.is_empty());
    for c in serve(&rb, &list_b, &["480p"]) {
        s.control(c).await;
    }
    assert!(s.has_stream_room(&rb) && s.file_revisions == [rb]);
}

/// A deletion withdraws every revision at its address up to its own `created_at` (NFX-02 §6),
/// whichever task served it. Revision A (100) is the seed task's and B (200) a watch's: the seed
/// task's check of A forgets up to the deletion's date, so one dated 250 withdraws B too, and
/// one dated 150 leaves B served.
#[tokio::test]
async fn a_deletion_withdraws_every_revision_up_to_its_own_date() {
    for (deleted_at, b_stays) in [(250, false), (150, true)] {
        let mut s = state(16).await;
        let store = s.uploader.store.clone();
        let (root_a, list_a) = stored_renditions(&*store, "A", &["720p", "1080p"]);
        let (root_b, list_b) = stored_renditions(&*store, "B", &["720p", "480p"]);
        let (ra, rb) = (rev(&owner(), 100, &root_a), rev(&owner(), 200, &root_b));
        for (r, list, ids) in [
            (&ra, list_a, ["720p", "1080p"]),
            (&rb, list_b, ["720p", "480p"]),
        ] {
            let specs = ids.iter().map(|id| stream_spec(id, r)).collect();
            s.control(Control::Serve(specs)).await;
            s.control(Control::ServeFiles {
                revision: r.clone(),
                list,
            })
            .await;
        }
        // The daemon's `forget_swarms(A, deleted_at)`: one `Forget`, the files and the rooms.
        s.control(Control::Forget {
            manifest_a: owner(),
            created_at: deleted_at,
        })
        .await;
        assert!(!s.rooms.contains_key(&stream_key("1080p")), "A's alone");
        if b_stays {
            let owners: Vec<Revision> = s.rooms[&stream_key("720p")]
                .owners
                .iter()
                .map(|(o, _)| o.clone())
                .collect();
            assert_eq!(owners, std::slice::from_ref(&rb), "{deleted_at}");
            assert!(s.rooms.contains_key(&stream_key("480p")));
            let video = Room::video(&owner()).unwrap().pubkey().to_owned();
            assert!(s.rooms[&video].files.has_list(&root_b));
            assert_eq!(s.file_revisions, [rb]);
        } else {
            assert!(s.rooms.is_empty(), "{deleted_at}: B withdrawn too");
            assert!(s.files.is_empty() && s.file_revisions.is_empty() && s.holdings.is_empty());
        }
    }
}

/// A revision a deletion withdrew is never served again (NFX-02 §6): a watch that resolved it
/// before the deletion and admits it after registers neither its stream rooms nor its start-up
/// files, nor reads its beacons, whichever came first of the deletion and the admission. A
/// revision published after the deletion republishes the video and is served.
#[tokio::test]
async fn a_withdrawn_revision_is_never_served_again() {
    let mut s = state(16).await;
    s.nostr_stun = Some(NostrStun::default());
    s.rooms.clear();
    let store = s.uploader.store.clone();
    let (root, list) = stored_renditions(&*store, "B", &["720p", "480p"]);
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    // The daemon's `admit_swarms`: the rooms, then the files, then the beacons.
    let admit = |r: &Revision| {
        [
            Control::Serve(vec![stream_spec("720p", r), stream_spec("480p", r)]),
            Control::ServeFiles {
                revision: r.clone(),
                list: list.clone(),
            },
            Control::Beacons(owner()),
        ]
    };
    // The daemon's `forget_swarms`: one `Forget`, the files and the rooms.
    let forget = |at| Control::Forget {
        manifest_a: owner(),
        created_at: at,
    };
    let watched = |s: &State| s.nostr_stun.as_ref().unwrap().watched.contains(&owner());
    let nothing = |s: &State| {
        s.rooms.is_empty()
            && s.waiting.is_empty()
            && s.files.is_empty()
            && s.file_revisions.is_empty()
            && s.holdings.is_empty()
    };

    // Admitted, then deleted (250): withdrawn.
    let b = rev(&owner(), 200, &root);
    for c in admit(&b) {
        s.control(c).await;
    }
    assert!(s.rooms.contains_key(&stream_key("720p")) && s.rooms.contains_key(&video));
    assert!(watched(&s));
    s.control(forget(250)).await;
    assert!(nothing(&s) && !watched(&s));

    // Admitted after the deletion (the watch resolved it before): refused, rooms, files and
    // beacons alike; and so is an older revision, and one dated as the deletion.
    for r in [
        b.clone(),
        rev(&owner(), 100, &root),
        rev(&owner(), 250, &root),
    ] {
        for c in admit(&r) {
            s.control(c).await;
        }
        assert!(nothing(&s) && !watched(&s), "{}", r.created_at);
    }
    // Only the files, or only the rooms: refused too.
    s.control(Control::ServeFiles {
        revision: b.clone(),
        list: list.clone(),
    })
    .await;
    s.control(Control::Serve(vec![stream_spec("720p", &b)]))
        .await;
    assert!(nothing(&s));

    // An earlier deletion seen later moves nothing back: the latest date holds.
    s.control(forget(150)).await;
    for c in admit(&b) {
        s.control(c).await;
    }
    assert!(nothing(&s));

    // Republished after the deletion: served as any revision.
    let c = rev(&owner(), 300, &root);
    for m in admit(&c) {
        s.control(m).await;
    }
    assert!(s.rooms.contains_key(&stream_key("720p")) && s.rooms.contains_key(&video));
    assert!(s.rooms[&video].files.has_list(&root));
    assert_eq!(s.file_revisions, [c]);
    assert!(watched(&s));
    // Another creator's video is not touched by the deletion.
    let other = rev(&manifest_of('b'), 100, &root);
    s.control(Control::ServeFiles {
        revision: other.clone(),
        list,
    })
    .await;
    assert!(s.file_revisions.contains(&other));
}

/// Withdrawing the start-up files alone ([`Control::ForgetFiles`]) holds back no stream room of
/// the revision, whichever comes first: one served before stays, one admitted after joins; its
/// files are refused from then on. A full `Forget` withdraws both, past the files' date too, and
/// neither is served again.
#[tokio::test]
async fn a_withdrawal_of_the_files_alone_never_holds_back_a_stream_room() {
    for files_first in [false, true] {
        let mut s = state(16).await;
        s.rooms.clear();
        let store = s.uploader.store.clone();
        let (root, list) = stored_renditions(&*store, "A", &["720p"]);
        let a = rev(&owner(), 100, &root);
        let video = Room::video(&owner()).unwrap().pubkey().to_owned();
        let serve = |r: &Revision| Control::Serve(vec![stream_spec("720p", r)]);
        let serve_files = |r: &Revision| Control::ServeFiles {
            revision: r.clone(),
            list: list.clone(),
        };
        let forget_files = Control::ForgetFiles {
            manifest_a: owner(),
            created_at: 100,
        };
        if files_first {
            s.control(forget_files).await;
            s.control(serve(&a)).await;
        } else {
            s.control(serve(&a)).await;
            s.control(serve_files(&a)).await;
            assert!(s.rooms.contains_key(&video));
            s.control(forget_files).await;
        }
        assert!(
            s.rooms.contains_key(&stream_key("720p")),
            "files first: {files_first}"
        );
        s.control(serve_files(&a)).await;
        assert!(
            s.files.is_empty() && !s.rooms.contains_key(&video),
            "files first: {files_first}: the files stay withdrawn"
        );

        // A full `Forget`, dated later: the stream room goes, and neither a stream room nor the
        // files of a revision it covers is served again.
        s.control(Control::Forget {
            manifest_a: owner(),
            created_at: 150,
        })
        .await;
        assert!(s.rooms.is_empty(), "files first: {files_first}");
        let b = rev(&owner(), 120, &root);
        s.control(serve(&b)).await;
        s.control(serve_files(&b)).await;
        assert!(
            s.rooms.is_empty() && s.waiting.is_empty() && s.files.is_empty(),
            "files first: {files_first}: both refused"
        );
    }
}

/// A withdrawn revision's start-up files leave what a channel serves (NFX-02 §6, NFX-10 §6.10):
/// a file answer under way for one of them ends with `missing`, its `data` not yet written
/// dropped, on a channel that stays open; the answer for a file the remaining revision still
/// lists goes on.
#[tokio::test]
async fn a_withdrawn_revision_s_file_answer_under_way_ends_missing() {
    use bytes::Bytes;
    use nfx_proto::file_channel::{self as fc, Message};
    use str0m::channel::ChannelConfig;
    let (hi, _) = peers();
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    feed(&mut s, &hi[0].connect(&room(), unix_now()).unwrap());
    let (root_a, list_a, _) = stored_list(&*store, "a", &[]);
    let (root_b, list_b, _) = stored_list(&*store, "b", &[]);
    for (r, list) in [
        (rev(&owner(), 100, &root_a), list_a.clone()),
        (rev(&owner(), 200, &root_b), list_b.clone()),
    ] {
        s.control(Control::ServeFiles { revision: r, list }).await;
    }
    let init = |l: &Arc<nfx_proto::hashlist::HashList>| {
        l.files
            .iter()
            .find(|f| f.name == "i.mp4")
            .unwrap()
            .sha256
            .clone()
    };
    let (init_a, init_b) = (init(&list_a), init(&list_b));
    let stream = room().pubkey().to_owned();
    {
        let State {
            links,
            rooms,
            uploader,
            ..
        } = &mut s;
        let l = &mut links[0];
        let id = l.conn.rtc.direct_api().create_data_channel(ChannelConfig {
            label: fc::LABEL.into(),
            ..Default::default()
        });
        let mut f = FileChan::new(id, Instant::now(), 65_536, true);
        f.out.clear(); // our hello
        let files = &rooms[&stream].files;
        let store = &*uploader.store;
        let raw = |h: &str| {
            let mut b = [0u8; 32];
            hex::decode_to_slice(h, &mut b).unwrap();
            b
        };
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::Get {
                req: 1,
                sha: raw(&init_a),
            },
            Message::Get {
                req: 2,
                sha: raw(&init_b),
            },
        ] {
            let read = f.read(
                &m.encode().unwrap(),
                files,
                store,
                Instant::now(),
                &mut || true,
                &mut || true,
            );
            assert_eq!(read, crate::file_serve::Verdict::Fine);
        }
        // Both answers queued, none written.
        f.refill(0, usize::MAX, files, store, &mut |h| {
            store.get(h).ok().map(Bytes::from)
        });
        assert_eq!(f.out.len(), 4);
        l.conn.files = Some(f);
    }

    // A's deletion (dated 100): B, at the same address, stays.
    s.control(Control::ForgetFiles {
        manifest_a: owner(),
        created_at: 100,
    })
    .await;
    let f = s.links[0]
        .conn
        .files
        .as_ref()
        .expect("the channel stays open");
    let got: Vec<Message<'_>> = f
        .out
        .iter()
        .map(|(_, b)| Message::decode(b).unwrap())
        .collect();
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(
        matches!(got[0], Message::Data { req: 2, .. }),
        "B's init goes on"
    );
    assert_eq!(got[1], Message::End { req: 2 });
    assert_eq!(got[2], Message::Missing { req: 1 }, "A's ends");
    assert!(!s.links[0].conn.dead);
}

/// The store loses a served hash list (NFX-10 §6.10: a server serves only files of a hash list
/// it holds): at the next refresh, a file answer under way for a file only that list names ends
/// with `missing`, though no rendition's count changed; the answer for a file a list still held
/// names goes on.
#[tokio::test]
async fn a_hash_list_the_store_lost_ends_the_answers_under_way_at_the_next_refresh() {
    use bytes::Bytes;
    use nfx_proto::file_channel::{self as fc, Message};
    use str0m::channel::ChannelConfig;
    let (hi, _) = peers();
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    feed(&mut s, &hi[0].connect(&room(), unix_now()).unwrap());
    let (root_a, list_a, _) = stored_list(&*store, "a", &[]);
    let (root_b, list_b, _) = stored_list(&*store, "b", &[]);
    for (r, list) in [
        (rev(&owner(), 100, &root_a), list_a.clone()),
        (rev(&owner(), 200, &root_b), list_b.clone()),
    ] {
        s.control(Control::ServeFiles { revision: r, list }).await;
    }
    let init = |l: &Arc<nfx_proto::hashlist::HashList>| {
        l.files
            .iter()
            .find(|f| f.name == "i.mp4")
            .unwrap()
            .sha256
            .clone()
    };
    let (init_a, init_b) = (init(&list_a), init(&list_b));
    let stream = room().pubkey().to_owned();
    {
        let State {
            links,
            rooms,
            uploader,
            ..
        } = &mut s;
        let l = &mut links[0];
        let id = l.conn.rtc.direct_api().create_data_channel(ChannelConfig {
            label: fc::LABEL.into(),
            ..Default::default()
        });
        let mut f = FileChan::new(id, Instant::now(), 65_536, true);
        f.out.clear(); // our hello
        let files = &rooms[&stream].files;
        let store = &*uploader.store;
        let raw = |h: &str| {
            let mut b = [0u8; 32];
            hex::decode_to_slice(h, &mut b).unwrap();
            b
        };
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::Get {
                req: 1,
                sha: raw(&init_a),
            },
            Message::Get {
                req: 2,
                sha: raw(&init_b),
            },
        ] {
            let read = f.read(
                &m.encode().unwrap(),
                files,
                store,
                Instant::now(),
                &mut || true,
                &mut || true,
            );
            assert_eq!(read, crate::file_serve::Verdict::Fine);
        }
        // Both answers queued, none written.
        f.refill(0, usize::MAX, files, store, &mut |h| {
            store.get(h).ok().map(Bytes::from)
        });
        assert_eq!(f.out.len(), 4);
        l.conn.files = Some(f);
    }

    // A's hash list goes; its playlist, init and segments stay, so no count changes.
    store.remove(&root_a).unwrap();
    s.refresh_haves();
    let f = s.links[0]
        .conn
        .files
        .as_ref()
        .expect("the channel stays open");
    let got: Vec<Message<'_>> = f
        .out
        .iter()
        .map(|(_, b)| Message::decode(b).unwrap())
        .collect();
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(
        matches!(got[0], Message::Data { req: 2, .. }),
        "B's init goes on"
    );
    assert_eq!(got[1], Message::End { req: 2 });
    assert_eq!(got[2], Message::Missing { req: 1 }, "A's ends");
    assert!(!s.links[0].conn.dead);
}

/// Creators a, b and c share the room's stream room (NFX-10 §2), a's segments served there
/// last. Forgetting c, which was not serving, leaves a connection's upload of a's segment as it
/// is. Forgetting a switches the room to b's segments: that upload ends, `Absent` instead of the
/// rest of it, and the new announcement follows.
#[tokio::test]
async fn a_withdrawn_owner_s_upload_ends_and_an_inactive_one_s_goes_on() {
    use crate::p2pml::{self, Command};
    use crate::rtc_serve::announceable;
    use str0m::channel::ChannelConfig;
    let (hi, _) = peers();
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let seg = |who: char| store.put(format!("{who}'s segment").as_bytes()).unwrap();
    for who in ['b', 'c', 'a'] {
        s.control(Control::Serve(vec![RoomSpec {
            segments: vec![seg(who)],
            ..stream_spec("720p", &rev(&manifest_of(who), 1, ""))
        }]))
        .await;
    }
    let stream = room().pubkey().to_owned();
    assert_eq!(s.rooms[&stream].swarm.segments, [seg('a')]);
    feed(&mut s, &hi[0].connect(&room(), unix_now()).unwrap());
    {
        let State {
            links,
            rooms,
            uploader,
            ..
        } = &mut s;
        let l = &mut links[0];
        let id = l.conn.rtc.direct_api().create_data_channel(ChannelConfig {
            label: "segments".into(),
            ..Default::default()
        });
        l.conn.channel = Some(id);
        l.opened = true;
        let request = Command::Request {
            id: 0,
            request: 7,
            from: 0,
        };
        uploader.command(
            &mut l.conn,
            request,
            Some(&rooms[&stream].swarm),
            Instant::now(),
        );
    }
    let upload = |s: &State| {
        s.links[0]
            .conn
            .queued_messages()
            .iter()
            .filter(|(tag, _)| *tag == Some(7))
            .count()
    };
    let before = upload(&s);
    assert!(before >= 3, "Data, the bytes, Completed");

    // c was not serving: nothing changes for the connection.
    s.control(Control::Forget {
        manifest_a: manifest_of('c'),
        created_at: 1,
    })
    .await;
    assert_eq!(upload(&s), before);
    assert_eq!(s.links[0].conn.queued_messages().len(), before);

    // a was: b's segments now, and a's upload ends.
    s.control(Control::Forget {
        manifest_a: manifest_of('a'),
        created_at: 1,
    })
    .await;
    let r = &s.rooms[&stream];
    assert_eq!(r.swarm.segments, [seg('b')]);
    let got: Vec<Vec<u8>> = s.links[0]
        .conn
        .queued_messages()
        .into_iter()
        .map(|(_, b)| b.to_vec())
        .collect();
    let mut want = p2pml::encode(&Command::Absent { id: 0, request: 7 }).unwrap();
    want.extend(
        p2pml::encode(&Command::Announcement {
            loaded: announceable(&r.swarm.loaded),
            loading: vec![],
        })
        .unwrap(),
    );
    assert_eq!(got, want);
    assert!(!s.links[0].conn.dead, "the connection stays");
}

/// A deletion withdraws a revision's start-up files and its segments in one control step
/// ([`Control::Forget`]), so no request is answered from one and refused by the other. A and B
/// are revisions of one video sharing its stream room, A's segments served last. On a connection
/// there, A's init is being answered on the file channel and A's segment uploaded on the other:
/// one `Forget` up to A ends both, and B's files and segments are served on.
#[tokio::test]
async fn one_forget_ends_the_file_answers_and_the_uploads_of_what_it_withdraws() {
    use crate::p2pml::{self, Command};
    use crate::rtc_serve::announceable;
    use bytes::Bytes;
    use nfx_proto::file_channel::{self as fc, Message};
    use str0m::channel::ChannelConfig;
    let (hi, _) = peers();
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let sha = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
    let (root_a, list_a, segs_a) = stored_list(&*store, "a", &[]);
    let (root_b, list_b, segs_b) = stored_list(&*store, "b", &[]);
    let (ra, rb) = (rev(&owner(), 100, &root_a), rev(&owner(), 200, &root_b));
    for (r, list, segs) in [(&rb, list_b, &segs_b), (&ra, list_a.clone(), &segs_a)] {
        s.control(Control::Serve(vec![RoomSpec {
            segments: segs.iter().map(|b| sha(b)).collect(),
            ..stream_spec("720p", r)
        }]))
        .await;
        s.control(Control::ServeFiles {
            revision: r.clone(),
            list,
        })
        .await;
    }
    let stream = room().pubkey().to_owned();
    assert_eq!(
        s.rooms[&stream].swarm.segments[0],
        sha(&segs_a[0]),
        "A's, last"
    );
    feed(&mut s, &hi[0].connect(&room(), unix_now()).unwrap());
    let init_a = list_a
        .files
        .iter()
        .find(|f| f.name == "i.mp4")
        .unwrap()
        .sha256
        .clone();
    {
        let State {
            links,
            rooms,
            uploader,
            ..
        } = &mut s;
        let l = &mut links[0];
        // The segment channel: A's segment 0 under way.
        let id = l.conn.rtc.direct_api().create_data_channel(ChannelConfig {
            label: "segments".into(),
            ..Default::default()
        });
        l.conn.channel = Some(id);
        l.opened = true;
        let request = Command::Request {
            id: 0,
            request: 7,
            from: 0,
        };
        uploader.command(
            &mut l.conn,
            request,
            Some(&rooms[&stream].swarm),
            Instant::now(),
        );
        // The file channel: A's init under way.
        let id = l.conn.rtc.direct_api().create_data_channel(ChannelConfig {
            label: fc::LABEL.into(),
            ..Default::default()
        });
        let mut f = FileChan::new(id, Instant::now(), 65_536, true);
        f.out.clear(); // our hello
        let files = &rooms[&stream].files;
        let store = &*uploader.store;
        let mut raw = [0u8; 32];
        hex::decode_to_slice(&init_a, &mut raw).unwrap();
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::Get { req: 1, sha: raw },
        ] {
            let read = f.read(
                &m.encode().unwrap(),
                files,
                store,
                Instant::now(),
                &mut || true,
                &mut || true,
            );
            assert_eq!(read, crate::file_serve::Verdict::Fine);
        }
        f.refill(0, usize::MAX, files, store, &mut |h| {
            store.get(h).ok().map(Bytes::from)
        });
        assert_eq!(f.out.len(), 2, "its data and its end");
        l.conn.files = Some(f);
    }
    let upload = s.links[0]
        .conn
        .queued_messages()
        .iter()
        .filter(|(tag, _)| *tag == Some(7))
        .count();
    assert!(upload >= 3, "Data, the bytes, Completed");

    // A's deletion (dated 100), in one step: both answers end.
    s.control(Control::Forget {
        manifest_a: owner(),
        created_at: 100,
    })
    .await;
    let r = &s.rooms[&stream];
    assert_eq!(r.swarm.segments[0], sha(&segs_b[0]), "B's now");
    assert!(r.files.has_list(&root_b) && !r.files.has_list(&root_a));
    let got: Vec<Vec<u8>> = s.links[0]
        .conn
        .queued_messages()
        .into_iter()
        .map(|(_, b)| b.to_vec())
        .collect();
    let mut want = p2pml::encode(&Command::Absent { id: 0, request: 7 }).unwrap();
    want.extend(
        p2pml::encode(&Command::Announcement {
            loaded: announceable(&r.swarm.loaded),
            loading: vec![],
        })
        .unwrap(),
    );
    assert_eq!(got, want, "the upload ends");
    let f = s.links[0]
        .conn
        .files
        .as_ref()
        .expect("the file channel stays");
    let got: Vec<Vec<u8>> = f.out.iter().map(|(_, b)| b.to_vec()).collect();
    assert_eq!(
        got,
        [Message::Missing { req: 1 }.encode().unwrap()],
        "the file answer ends"
    );
    assert!(!s.links[0].conn.dead);
    assert_eq!(s.file_revisions, [rb]);
}

/// An admission that changes a shared stream room's segments (another creator's video of its
/// video-id served there last, NFX-10 §2) ends an upload of a segment the room no longer names
/// at its id, as a withdrawal does; one still named there goes on. Forgetting a revision that
/// was not serving then leaves an upload that started under the one that is alone.
#[tokio::test]
async fn an_admission_that_remaps_a_room_ends_an_upload_it_names_no_more() {
    use crate::p2pml::{self, Command};
    use crate::rtc_serve::announceable;
    use str0m::channel::ChannelConfig;
    let (hi, _) = peers();
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    let seg = |what: &str| store.put(what.as_bytes()).unwrap();
    let spec = |who: char, segments: Vec<String>| RoomSpec {
        segments,
        ..stream_spec("720p", &rev(&manifest_of(who), 1, ""))
    };
    s.control(Control::Serve(vec![spec(
        'a',
        vec![seg("a's 0"), seg("a's 1")],
    )]))
    .await;
    let stream = room().pubkey().to_owned();
    feed(&mut s, &hi[0].connect(&room(), unix_now()).unwrap());
    {
        let l = &mut s.links[0];
        let id = l.conn.rtc.direct_api().create_data_channel(ChannelConfig {
            label: "segments".into(),
            ..Default::default()
        });
        l.conn.channel = Some(id);
        l.opened = true;
    }
    let ask = |s: &mut State, request: u64| {
        let State {
            links,
            rooms,
            uploader,
            ..
        } = s;
        let cmd = Command::Request {
            id: 0,
            request,
            from: 0,
        };
        uploader.command(
            &mut links[0].conn,
            cmd,
            Some(&rooms[&stream].swarm),
            Instant::now(),
        );
    };
    let queued = |s: &State| -> Vec<Vec<u8>> {
        s.links[0]
            .conn
            .queued_messages()
            .into_iter()
            .map(|(_, b)| b.to_vec())
            .collect()
    };
    let announcement = |s: &State| {
        p2pml::encode(&Command::Announcement {
            loaded: announceable(&s.rooms[&stream].swarm.loaded),
            loading: vec![],
        })
        .unwrap()
    };

    // a's segment 0 under way. b admitted, naming the same segment at id 0: it goes on.
    ask(&mut s, 7);
    let mut want = queued(&s);
    assert!(want.len() >= 3, "Data, the bytes, Completed");
    s.control(Control::Serve(vec![spec(
        'b',
        vec![seg("a's 0"), seg("b's 1")],
    )]))
    .await;
    let to_b = announcement(&s);
    want.extend(to_b.clone());
    assert_eq!(queued(&s), want, "still named at its id");

    // c admitted, naming another segment there: the upload ends, `Absent` instead of the rest,
    // before c's announcement.
    s.control(Control::Serve(vec![spec(
        'c',
        vec![seg("c's 0"), seg("c's 1")],
    )]))
    .await;
    assert_eq!(s.rooms[&stream].swarm.segments[0], seg("c's 0"));
    let mut want = to_b;
    want.extend(p2pml::encode(&Command::Absent { id: 0, request: 7 }).unwrap());
    want.extend(announcement(&s));
    assert_eq!(queued(&s), want);

    // c's segment 0 under way. a and b, which are not serving, forgotten: it goes on.
    ask(&mut s, 8);
    let want = queued(&s);
    assert!(want.len() > 3);
    for who in ['a', 'b'] {
        s.control(Control::Forget {
            manifest_a: manifest_of(who),
            created_at: 1,
        })
        .await;
    }
    assert_eq!(s.rooms[&stream].swarm.segments[0], seg("c's 0"));
    assert_eq!(queued(&s), want, "an upload under c is c's");
    assert!(!s.links[0].conn.dead);
}

/// [`Control::Admit`] for `revision`: what the endpoint did with it.
async fn admit(
    s: &mut State,
    specs: Vec<RoomSpec>,
    revision: &Revision,
    list: Arc<nfx_proto::hashlist::HashList>,
) -> Admitted {
    let (reply, got) = tokio::sync::oneshot::channel();
    s.control(Control::Admit {
        specs,
        revision: revision.clone(),
        list,
        reply,
    })
    .await;
    got.await.unwrap()
}

/// An admission serves a revision's start-up files only beside a stream room of it that the
/// endpoint took: joined, or waiting for candidates to be gathered (NFX-10 §6.9). With every one
/// it needs refused at [`MAX_ROOMS`], none: no video room waits for a slot, no file of it is
/// registered, and the caller is told. A revision a deletion withdrew is refused whole.
#[tokio::test]
async fn an_admission_serves_files_only_beside_a_stream_room_it_took() {
    let video = Room::video(&owner()).unwrap().pubkey().to_owned();
    let kind = RoomKind::Video {
        manifest_a: owner(),
    };
    let video_waits = |s: &State| s.waiting.iter().any(|w| w.kind == kind);

    // At the cap, its only room (1080p) refused: nothing of it.
    let mut s = state(16).await;
    let store = s.uploader.store.clone();
    for i in 1..MAX_ROOMS {
        let v = format!("nfx:mainnet:1:filler-{i}");
        let room = Room::derive(&format!("nfx/1/web/{v}/720p"));
        s.rooms.insert(
            room.pubkey().to_owned(),
            room_state(room, &v, RoomKind::Stream),
        );
    }
    let (root, list, _) = stored_list(&*store, "a", &[]);
    let r = rev(&owner(), 1, &root);
    let got = admit(&mut s, vec![stream_spec("1080p", &r)], &r, list.clone()).await;
    assert_eq!(got, Admitted::NoRoom);
    assert!(!s.rooms.contains_key(&stream_key("1080p")));
    assert!(
        !s.rooms.contains_key(&video) && !video_waits(&s),
        "no video room"
    );
    assert!(s.file_revisions.is_empty() && !s.files.contains_key(&owner()));
    assert!(!s.holdings.contains_key(&root));
    // ... and none with no stream room asked at all.
    let mut s = state(16).await;
    assert_eq!(
        admit(&mut s, vec![], &r, list.clone()).await,
        Admitted::NoRoom
    );
    assert!(s.file_revisions.is_empty() && !video_waits(&s));

    // A room taken (720p, joined already): its files beside it, and its video room.
    let mut s = state(16).await;
    let got = admit(&mut s, vec![stream_spec("720p", &r)], &r, list.clone()).await;
    assert_eq!(got, Admitted::Rooms);
    assert!(s.rooms.contains_key(&video), "joined");
    assert!(s.rooms[&video].files.has_list(&root));
    assert_eq!(s.file_revisions, std::slice::from_ref(&r));

    // Candidates not gathered yet: its room waits, and so do its files' video room.
    let mut s = state(16).await;
    s.gathered = false;
    let got = admit(&mut s, vec![stream_spec("1080p", &r)], &r, list.clone()).await;
    assert_eq!(got, Admitted::Rooms);
    assert!(
        s.waiting
            .iter()
            .any(|w| w.owner == r && w.kind == RoomKind::Stream)
    );
    assert!(video_waits(&s));
    assert_eq!(s.file_revisions, std::slice::from_ref(&r));

    // Its files alone withdrawn first (`Mesh::forget_files`): its room taken, and told so, but
    // none of its files, and no video room.
    let mut s = state(16).await;
    s.control(Control::ForgetFiles {
        manifest_a: owner(),
        created_at: 5,
    })
    .await;
    let got = admit(&mut s, vec![stream_spec("720p", &r)], &r, list.clone()).await;
    assert_eq!(got, Admitted::RoomsWithoutFiles);
    assert!(
        s.rooms[&stream_key("720p")]
            .owners
            .iter()
            .any(|(o, _)| *o == r),
        "its room"
    );
    assert!(s.file_revisions.is_empty() && !s.files.contains_key(&owner()));
    assert!(!s.rooms.contains_key(&video) && !video_waits(&s));

    // Withdrawn by a deletion first: refused, nothing kept, nothing waits.
    let mut s = state(16).await;
    s.control(Control::Forget {
        manifest_a: owner(),
        created_at: 5,
    })
    .await;
    let got = admit(&mut s, vec![stream_spec("1080p", &r)], &r, list).await;
    assert_eq!(got, Admitted::Withdrawn);
    assert!(s.waiting.is_empty() && s.file_revisions.is_empty());
    assert!(!s.rooms.contains_key(&stream_key("1080p")));
}

/// Candidates not gathered yet, two revisions of one address are admitted: each one's stream room
/// waits, and so each one's start-up files are served. Once they are gathered, the earlier one's
/// room (720p) joins and the later one's (1080p) is refused at [`MAX_ROOMS`]: the later one, with
/// no stream room left, has its files served no more, as had it been refused at its admission
/// (NFX-10 §6.9). The earlier one keeps its own, and its video room still waits for a slot: what
/// goes is withdrawn by revision, where a cutoff at the later one's date would take the earlier
/// one's too.
#[tokio::test]
async fn a_revision_whose_waiting_room_is_refused_once_gathered_serves_no_files() {
    let mut s = state(16).await;
    s.gathered = false;
    let store = s.uploader.store.clone();
    for i in 1..MAX_ROOMS {
        let v = format!("nfx:mainnet:1:filler-{i}");
        let room = Room::derive(&format!("nfx/1/web/{v}/720p"));
        s.rooms.insert(
            room.pubkey().to_owned(),
            room_state(room, &v, RoomKind::Stream),
        );
    }
    let (root_1, list_1, _) = stored_list(&*store, "1", &[]);
    let (root_2, list_2, _) = stored_list(&*store, "2", &[]);
    let (r1, r2) = (rev(&owner(), 1, &root_1), rev(&owner(), 2, &root_2));
    let got = admit(&mut s, vec![stream_spec("720p", &r1)], &r1, list_1).await;
    assert_eq!(got, Admitted::Rooms);
    let got = admit(&mut s, vec![stream_spec("1080p", &r2)], &r2, list_2).await;
    assert_eq!(got, Admitted::Rooms);
    assert_eq!(s.file_revisions, [r1.clone(), r2.clone()]);

    s.gathered = true;
    s.join_waiting().await;
    let joined = &s.rooms[&stream_key("720p")];
    assert!(joined.owners.iter().any(|(o, _)| *o == r1), "720p joined");
    assert!(!s.rooms.contains_key(&stream_key("1080p")), "1080p refused");
    assert_eq!(s.file_revisions, [r1], "the later one's files go, alone");
    let files = &s.files[&owner()];
    assert!(files.has_list(&root_1) && !files.has_list(&root_2));
    assert!(s.holdings.contains_key(&root_1) && !s.holdings.contains_key(&root_2));
    let kind = RoomKind::Video {
        manifest_a: owner(),
    };
    assert!(
        s.waiting.iter().any(|w| w.kind == kind),
        "the earlier one's video room waits for a slot"
    );
    assert!(s.serves_address(&owner()));
}
