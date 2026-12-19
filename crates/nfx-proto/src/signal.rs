//! Signaling over Nostr (NFX-10 §6): kind-25050 events with `i` = `nfx-mesh/1`, through
//! which mesh peers find each other and exchange WebRTC offers and answers on stock relays,
//! with no tracker. Signaling-compatible with the NIP-DC draft §§2, 4–6 (its room proof,
//! presence, offer and answer); not a NIP-DC implementation.
//!
//! - [`Room`]: one per stream swarm (NFX-10 §2), its key derived from the swarm ID; and one per
//!   video, its **video room** (§6.9), derived from the manifest's address alone
//!   ([`video_room_id`], [`Room::video`]).
//! - [`Session`]: a page's (or node's) per-session key and id; it builds every event, and
//!   opens the offers and answers sent to it.
//! - [`read`]: the reader's checks, in an order that does the cheap ones first and decrypts
//!   nothing: an event of another protocol, of a type nfx-mesh/1 does not use, or addressed
//!   to another session is [`Parsed::Ignored`]; anything else that fails is an error.
//!
//! Pure: callers pass `now`, the session secret and every NIP-44 nonce.

use k256::schnorr::SigningKey;

use crate::event::{Event, public_key_hex, sign_digest, verify_digest};
use crate::hex32::{decode, is_lower_hex, parse_u64_strict};
use crate::{Error, Result, nip44, sha256};

/// The signaling kind (ephemeral; the NIP-DC draft's).
pub const KIND_SIGNAL: u16 = 25050;
/// The `i` tag: the protocol identifier. Readers ignore every other.
pub const PROTOCOL: &str = "nfx-mesh/1";
/// The `y` tag: the application.
pub const APP: &str = "nfx";
/// The label the room secret is derived under.
pub const ROOM_LABEL: &str = "nfx/1/web/room";
/// The prefix of every video room ID (NFX-10 §6.9). No stream swarm ID begins with it: those
/// continue `nfx/1/web/nfx:`, since a namespace begins `nfx:`.
pub const VIDEO_ROOM_PREFIX: &str = "nfx/1/web/video/";
/// A presence's lifetime: `expiration - created_at` is at most this, and senders use it.
pub const PRESENCE_TTL: u64 = 90;
/// How often a session repeats its presence, in seconds.
pub const PRESENCE_INTERVAL: u64 = 30;
/// The least time between two of a session's `connect`s in one room, in seconds (NFX-10
/// §6.6): NFX-04 §2 admits one presence per 10 s per key, room and type.
pub const PRESENCE_MIN_GAP: u64 = 10;
/// Oldest `created_at` accepted, in seconds before `now`.
pub const MAX_AGE: u64 = 60;
/// Newest `created_at` accepted, in seconds after `now`.
pub const MAX_FUTURE: u64 = 30;
/// Largest offer or answer `content` (the NIP-44 payload), in bytes.
pub const MAX_CONTENT: usize = 32 * 1024;

/// A mesh room: the key pair of one stream swarm.
#[derive(Clone)]
pub struct Room {
    secret: [u8; 32],
    pubkey: String,
}

impl core::fmt::Debug for Room {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Room")
            .field("pubkey", &self.pubkey)
            .finish_non_exhaustive()
    }
}

/// `h_0` of the room derivation: `sha256(utf8(ROOM_LABEL) || 0x00 || utf8(stream swarm ID))`.
#[must_use]
pub fn room_h0(stream_swarm_id: &str) -> [u8; 32] {
    let mut pre = Vec::with_capacity(ROOM_LABEL.len() + 1 + stream_swarm_id.len());
    pre.extend_from_slice(ROOM_LABEL.as_bytes());
    pre.push(0);
    pre.extend_from_slice(stream_swarm_id.as_bytes());
    sha256(&pre)
}

/// The video room ID of a manifest address `38504:<creator key>:<namespace>:<video-id>` (the
/// `a` value of the video's beacons and lookups): [`VIDEO_ROOM_PREFIX`] then that address
/// (NFX-10 §6.9). Refuses anything that is not a kind-38504 address with a 64-lowercase-hex
/// creator and a valid `<namespace>:<video-id>`.
pub fn video_room_id(manifest_address: &str) -> Result<String> {
    let (creator, video) = crate::beacon::parse_a_tag(manifest_address)?;
    Ok(format!(
        "{VIDEO_ROOM_PREFIX}{}:{creator}:{video}",
        crate::KIND_MANIFEST
    ))
}

/// Whether `h` is a secp256k1 secret key: `0 < h < n`, read big-endian.
#[must_use]
pub fn is_valid_scalar(h: &[u8; 32]) -> bool {
    SigningKey::from_bytes(&(*h).into()).is_ok()
}

impl Room {
    /// The room of a stream swarm: the first of `h_0`, `sha256(h_0)`, `sha256(sha256(h_0))`, …
    /// that is a valid secret key.
    #[must_use]
    pub fn derive(stream_swarm_id: &str) -> Self {
        let mut h = room_h0(stream_swarm_id);
        while !is_valid_scalar(&h) {
            h = sha256(&h);
        }
        Self::from_secret(h).expect("a valid scalar")
    }

    /// The video room of a manifest address (NFX-10 §6.9): derived as a stream room is, from
    /// [`video_room_id`].
    pub fn video(manifest_address: &str) -> Result<Self> {
        Ok(Self::derive(&video_room_id(manifest_address)?))
    }

    /// A room from its secret (tests and vectors).
    pub fn from_secret(secret: [u8; 32]) -> Result<Self> {
        let pubkey = public_key_hex(&secret)?;
        Ok(Self { secret, pubkey })
    }

    /// The room public key, 64 lowercase hex: the `P` tag.
    #[must_use]
    pub fn pubkey(&self) -> &str {
        &self.pubkey
    }

    /// The room secret. Not a secret from anyone who has the manifest (NFX-10 §6.1).
    #[must_use]
    pub fn secret(&self) -> &[u8; 32] {
        &self.secret
    }
}

/// The type of a signaling event (`t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    Connect,
    Disconnect,
    Offer,
    Answer,
}

impl Type {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
            Self::Offer => "offer",
            Self::Answer => "answer",
        }
    }

    fn parse(t: &str) -> Option<Self> {
        Some(match t {
            "connect" => Self::Connect,
            "disconnect" => Self::Disconnect,
            "offer" => Self::Offer,
            "answer" => Self::Answer,
            _ => return None,
        })
    }
}

/// What a valid signaling event says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// Presence until `expiration`.
    Connect {
        expiration: u64,
    },
    Disconnect,
    /// An SDP offer to this session (NIP-44 payload; [`Session::open`]).
    Offer {
        content: String,
    },
    /// An SDP answer to the offer whose event id is `offer`.
    Answer {
        offer: String,
        content: String,
    },
}

/// A valid signaling event of the room, for this reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub id: String,
    /// The sender's session key.
    pub sender: String,
    /// The sender's session id (`d`).
    pub session: String,
    pub created_at: u64,
    pub signal: Signal,
}

/// The outcome of [`read`] for an event that is not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Ours(Received),
    /// Not this reader's: another protocol identifier, a type nfx-mesh/1 does not use, or a
    /// directed event for another session. Dropped silently.
    Ignored(&'static str),
}

fn bad(reason: impl core::fmt::Display) -> Error {
    Error::Event(format!("signal: {reason}"))
}

/// The room-proof challenge of NIP-DC §§5–6: for presence, the JSON of
/// `["nip-dc-presence-v1", t, P, d, i, y, version, expiration, content]` (absent tags as
/// `""`); for directed events, the JSON of `[p, content]`.
pub fn challenge(t: &str, tags: &[Vec<String>], content: &str) -> Result<String> {
    fn value<'a>(tags: &'a [Vec<String>], name: &str) -> &'a str {
        tags.iter()
            .find(|tag| tag.first().is_some_and(|n| n == name))
            .and_then(|tag| tag.get(1))
            .map_or("", String::as_str)
    }
    let first = |name: &str| value(tags, name);
    let json = if t == "connect" || t == "disconnect" {
        serde_json::to_string(&[
            "nip-dc-presence-v1",
            t,
            first("P"),
            first("d"),
            first("i"),
            first("y"),
            first("version"),
            first("expiration"),
            content,
        ])
    } else {
        let p = first("p");
        if p.is_empty() {
            return Err(bad("a directed event's room proof needs its p"));
        }
        serde_json::to_string(&[p, content])
    };
    Ok(json.expect("serializing strings cannot fail"))
}

/// The room-proof id (NIP-DC §2.1): sha256 of the NIP-01 JSON of
/// `[0, P, created_at, kind, pubkey, challenge, ""]`.
#[must_use]
pub fn roomproof_id(
    room: &str,
    created_at: u64,
    kind: u16,
    pubkey: &str,
    challenge: &str,
) -> [u8; 32] {
    let json = serde_json::to_string(&(0u8, room, created_at, kind, pubkey, challenge, ""))
        .expect("serializing strings and integers cannot fail");
    sha256(json.as_bytes())
}

/// A session: the key every event is signed with and the session id (`d`). Fresh and random
/// for each page session (or node run), never a user's identity key.
#[derive(Clone)]
pub struct Session {
    secret: [u8; 32],
    pubkey: String,
    id: String,
}

impl core::fmt::Debug for Session {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Session")
            .field("pubkey", &self.pubkey)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// A session from 32 random bytes (a valid secret key) and 16 random bytes (its id).
    pub fn new(secret: [u8; 32], id: [u8; 16]) -> Result<Self> {
        let pubkey = public_key_hex(&secret)?;
        Ok(Self {
            secret,
            pubkey,
            id: hex::encode(id),
        })
    }

    /// The session's public key, 64 lowercase hex.
    #[must_use]
    pub fn pubkey(&self) -> &str {
        &self.pubkey
    }

    /// The session id, 32 lowercase hex.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    fn build(
        &self,
        room: &Room,
        t: Type,
        created_at: u64,
        directed: Option<(&str, Option<&str>)>,
        expiration: Option<u64>,
        content: String,
    ) -> Result<Event> {
        let mut tags = vec![
            vec!["t".to_owned(), t.as_str().to_owned()],
            vec!["P".to_owned(), room.pubkey.clone()],
            vec!["d".to_owned(), self.id.clone()],
            vec!["i".to_owned(), PROTOCOL.to_owned()],
            vec!["y".to_owned(), APP.to_owned()],
        ];
        if let Some((to, offer)) = directed {
            if !is_lower_hex(to, 64) {
                return Err(bad("the receiver is not 64 lowercase hex"));
            }
            tags.push(vec!["p".to_owned(), to.to_owned()]);
            if let Some(offer) = offer {
                if !is_lower_hex(offer, 64) {
                    return Err(bad("the offer id is not 64 lowercase hex"));
                }
                tags.push(vec!["e".to_owned(), offer.to_owned()]);
            }
        }
        if let Some(expiration) = expiration {
            tags.push(vec!["expiration".to_owned(), expiration.to_string()]);
        }
        let ch = challenge(t.as_str(), &tags, &content)?;
        let id = roomproof_id(&room.pubkey, created_at, KIND_SIGNAL, &self.pubkey, &ch);
        let sig = sign_digest(&room.secret, &id)?;
        tags.push(vec![
            "roomproof".to_owned(),
            hex::encode(id),
            hex::encode(sig),
        ]);
        Event::sign(&self.secret, created_at, KIND_SIGNAL, tags, content)
    }

    /// This session's presence in `room`, signed at `created_at` (send it at once: relays
    /// refuse ephemeral events older than about 60 s), expiring [`PRESENCE_TTL`] later.
    pub fn connect(&self, room: &Room, created_at: u64) -> Result<Event> {
        self.build(
            room,
            Type::Connect,
            created_at,
            None,
            Some(created_at + PRESENCE_TTL),
            String::new(),
        )
    }

    /// This session leaving `room`.
    pub fn disconnect(&self, room: &Room, created_at: u64) -> Result<Event> {
        self.build(
            room,
            Type::Disconnect,
            created_at,
            None,
            None,
            String::new(),
        )
    }

    fn encrypt_sdp(&self, to: &str, sdp: &str, nonce: &[u8; 32]) -> Result<String> {
        if !is_sdp(sdp) {
            return Err(bad("not an SDP"));
        }
        let content = nip44::encrypt(&nip44::conversation_key(&self.secret, to)?, sdp, nonce)?;
        if content.len() > MAX_CONTENT {
            return Err(bad("the SDP is too large for one event"));
        }
        Ok(content)
    }

    /// An offer of `sdp` (complete, with every candidate) to the session `to`, encrypted
    /// with NIP-44 under `nonce` (fresh and random for every message).
    pub fn offer(
        &self,
        room: &Room,
        to: &str,
        sdp: &str,
        nonce: &[u8; 32],
        created_at: u64,
    ) -> Result<Event> {
        let content = self.encrypt_sdp(to, sdp, nonce)?;
        self.build(
            room,
            Type::Offer,
            created_at,
            Some((to, None)),
            None,
            content,
        )
    }

    /// The answer `sdp` to the offer event `offer_id` from the session `to`.
    pub fn answer(
        &self,
        room: &Room,
        to: &str,
        offer_id: &str,
        sdp: &str,
        nonce: &[u8; 32],
        created_at: u64,
    ) -> Result<Event> {
        let content = self.encrypt_sdp(to, sdp, nonce)?;
        self.build(
            room,
            Type::Answer,
            created_at,
            Some((to, Some(offer_id))),
            None,
            content,
        )
    }

    /// The SDP of an offer or answer [`read`] accepted for this session: NIP-44 v2 from the
    /// sender, whose plaintext must be an SDP.
    pub fn open(&self, received: &Received) -> Result<String> {
        let content = match &received.signal {
            Signal::Offer { content } | Signal::Answer { content, .. } => content,
            _ => return Err(bad("only offers and answers carry an SDP")),
        };
        let sdp = nip44::decrypt(
            &nip44::conversation_key(&self.secret, &received.sender)?,
            content,
        )?;
        if !is_sdp(&sdp) {
            return Err(bad("the plaintext is not an SDP"));
        }
        Ok(sdp)
    }
}

/// An SDP's first line is `v=0`.
fn is_sdp(s: &str) -> bool {
    s.starts_with("v=0\r\n") || s.starts_with("v=0\n")
}

/// A single tag's value: `Ok(None)` if absent, an error if repeated or empty-valued.
fn single<'a>(ev: &'a Event, name: &str) -> Result<Option<&'a str>> {
    match ev.single_tag(name).map_err(bad)? {
        None => Ok(None),
        Some(values) => Ok(Some(values[0].as_str())),
    }
}

fn required<'a>(ev: &'a Event, name: &str) -> Result<&'a str> {
    single(ev, name)?.ok_or_else(|| bad(format!("missing `{name}` tag")))
}

/// The part of §6.5 step 1 that any reader shares: `Some(t)` for an nfx-mesh/1 event of
/// one of its four types, `None` (with why) for anything else of kind 25050.
fn ours(ev: &Event) -> Result<core::result::Result<Type, &'static str>> {
    if ev.kind != KIND_SIGNAL {
        return Err(bad("not kind 25050"));
    }
    // Other applications use 25050 too (NIP-DC with other protocol ids, hashtree): not ours.
    let mut protocols = ev.tag_values("i");
    match (protocols.next(), protocols.next()) {
        (Some([i, ..]), None) if i == PROTOCOL => {}
        _ => return Ok(Err("not nfx-mesh/1")),
    }
    Ok(Type::parse(required(ev, "t")?).ok_or("a type nfx-mesh/1 does not use"))
}

/// Whether `ev` says it is nfx-mesh/1: exactly one `i` tag, `nfx-mesh/1` (§6.5 step 1's
/// first test, before anything is parsed). A relay refuses every other kind-25050 event.
#[must_use]
pub fn is_nfx_mesh(ev: &Event) -> bool {
    let mut protocols = ev.tag_values("i");
    matches!((protocols.next(), protocols.next()), (Some([i, ..]), None) if i == PROTOCOL)
}

/// What §6.5 step 2 and 3 found in an event of type `t`: its session id, the receiver of a
/// directed event, and what it says.
struct Fields<'a> {
    session: &'a str,
    to: Option<&'a str>,
    signal: Signal,
}

/// §6.5 steps 2 and 3 after the room match: every tag of the type `t`, the content, and
/// freshness at `now`. No cryptography.
fn fields(ev: &Event, t: Type, now: u64) -> Result<Fields<'_>> {
    let session = required(ev, "d")?;
    if !is_lower_hex(session, 32) {
        return Err(bad("d is not 32 lowercase hex"));
    }
    if ev.created_at.saturating_add(MAX_AGE) < now {
        return Err(bad("too old"));
    }
    if ev.created_at > now.saturating_add(MAX_FUTURE) {
        return Err(bad("created in the future"));
    }
    let p = single(ev, "p")?;
    let expiration = single(ev, "expiration")?;
    let (signal, to) = match t {
        Type::Connect | Type::Disconnect => {
            if p.is_some() {
                return Err(bad("presence is not directed"));
            }
            if !ev.content.is_empty() {
                return Err(bad("presence content is not empty"));
            }
            if t == Type::Disconnect {
                if expiration.is_some() {
                    return Err(bad("a disconnect has no expiration"));
                }
                (Signal::Disconnect, None)
            } else {
                let expiration = expiration
                    .and_then(parse_u64_strict)
                    .ok_or_else(|| bad("a connect needs one decimal expiration"))?;
                if expiration <= ev.created_at || expiration - ev.created_at > PRESENCE_TTL {
                    return Err(bad("expiration is not within 90 s after created_at"));
                }
                if expiration <= now {
                    return Err(bad("expired presence"));
                }
                (Signal::Connect { expiration }, None)
            }
        }
        Type::Offer | Type::Answer => {
            let to = p.ok_or_else(|| bad("a directed event needs one p"))?;
            if !is_lower_hex(to, 64) {
                return Err(bad("p is not 64 lowercase hex"));
            }
            if expiration.is_some() {
                return Err(bad("an offer or answer has no expiration"));
            }
            if ev.content.len() > MAX_CONTENT {
                return Err(bad("content over 32 KiB"));
            }
            if ev.content.is_empty() || ev.content.starts_with('#') {
                return Err(bad("content is not a NIP-44 v2 payload"));
            }
            let content = ev.content.clone();
            let signal = if t == Type::Offer {
                if single(ev, "e")?.is_some() {
                    return Err(bad("an offer has no e"));
                }
                Signal::Offer { content }
            } else {
                let offer = required(ev, "e")?;
                if !is_lower_hex(offer, 64) {
                    return Err(bad("e is not 64 lowercase hex"));
                }
                Signal::Answer {
                    offer: offer.to_owned(),
                    content,
                }
            };
            (signal, Some(to))
        }
    };
    Ok(Fields {
        session,
        to,
        signal,
    })
}

/// §6.5 step 5: the event's NIP-01 id and signature, then its room proof against `room`.
fn verified(ev: &Event, t: Type, room: &str) -> Result<()> {
    ev.verify()?;
    let proof = ev.tag_values("roomproof").collect::<Vec<_>>();
    let [[id, sig, ..]] = proof.as_slice() else {
        return Err(bad("needs exactly one roomproof with an id and a sig"));
    };
    let ch = challenge(t.as_str(), &ev.tags, &ev.content)?;
    let want = roomproof_id(room, ev.created_at, KIND_SIGNAL, &ev.pubkey, &ch);
    if decode::<32>(id) != Some(want) {
        return Err(bad("roomproof id does not match"));
    }
    verify_digest(room, &want, sig).map_err(|_| bad("roomproof signature"))
}

/// Check a kind-25050 event received on `room`'s subscription by the session `me` (its
/// public key), at `now` (NFX-10 §6.5). Cheap checks come first; the signature and the
/// room proof are verified only for events this reader would use; nothing is decrypted
/// ([`Session::open`] does that).
pub fn read(ev: &Event, room: &str, me: &str, now: u64) -> Result<Parsed> {
    let t = match ours(ev)? {
        Ok(t) => t,
        Err(why) => return Ok(Parsed::Ignored(why)),
    };
    if required(ev, "y")? != APP {
        return Err(bad("y is not nfx"));
    }
    if required(ev, "P")? != room {
        return Err(bad("another room"));
    }
    let f = fields(ev, t, now)?;
    if f.to.is_some_and(|to| to != me) {
        return Ok(Parsed::Ignored("addressed to another session"));
    }
    verified(ev, t, room)?;
    Ok(Parsed::Ours(Received {
        id: ev.id.clone(),
        sender: ev.pubkey.clone(),
        session: f.session.to_owned(),
        created_at: ev.created_at,
        signal: f.signal,
    }))
}

/// A signaling event a relay may carry (NFX-04 §1, amended 2026-11-18): its room and type,
/// who sent it, and to whom (offers and answers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relayable {
    /// The room key `P` the event proves knowledge of.
    pub room: String,
    pub kind: Type,
    /// The sender's session key.
    pub sender: String,
    /// The receiver's session key, for an offer or answer.
    pub to: Option<String>,
}

/// A relay's check of a kind-25050 event at `now`: everything a reader checks (§6.5 steps
/// 1–3 and 5) except the two that need a session, the room it subscribed to and whether
/// an offer or answer is addressed to it. The room is the event's own `P`, which must be a
/// room key (64 lowercase hex) and is what the room proof is verified against. A relay
/// cannot check which network, video or application a room belongs to: kind 25050 carries
/// no `n`, and the room key hides the swarm ID it was derived from.
///
/// Unlike [`read`], another protocol or type is an error here, not ignored: a relay that
/// admits nfx-mesh/1 refuses everything else of kind 25050.
pub fn relayable(ev: &Event, now: u64) -> Result<Relayable> {
    let t = ours(ev)?.map_err(bad)?;
    if required(ev, "y")? != APP {
        return Err(bad("y is not nfx"));
    }
    let room = required(ev, "P")?;
    if !is_lower_hex(room, 64) {
        return Err(bad("P is not 64 lowercase hex"));
    }
    let f = fields(ev, t, now)?;
    verified(ev, t, room)?;
    Ok(Relayable {
        room: room.to_owned(),
        kind: t,
        sender: ev.pubkey.clone(),
        to: f.to.map(str::to_owned),
    })
}

/// The glare rule (NFX-10 §6.6): whether `me` sends the offer to `peer` (the lower
/// lowercase-hex session key offers; the other waits for it).
#[must_use]
pub fn offers_to(me: &str, peer: &str) -> bool {
    me < peer
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const SDP: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";

    fn pair() -> (Room, Session, Session) {
        let room = Room::derive("nfx/1/web/nfx:regtest:1:x/720p");
        let a = Session::new([1; 32], [2; 16]).unwrap();
        let b = Session::new([3; 32], [4; 16]).unwrap();
        (room, a, b)
    }

    #[test]
    fn an_offer_and_its_answer_round_trip() {
        let (room, a, b) = pair();
        let offer = a.offer(&room, b.pubkey(), SDP, &[5; 32], 1000).unwrap();
        let Parsed::Ours(got) = read(&offer, room.pubkey(), b.pubkey(), 1000).unwrap() else {
            panic!("ours")
        };
        assert_eq!(b.open(&got).unwrap(), SDP);
        assert_eq!(
            read(&offer, room.pubkey(), a.pubkey(), 1000).unwrap(),
            Parsed::Ignored("addressed to another session")
        );
        let answer = b
            .answer(&room, a.pubkey(), &offer.id, SDP, &[6; 32], 1001)
            .unwrap();
        let Parsed::Ours(got) = read(&answer, room.pubkey(), a.pubkey(), 1001).unwrap() else {
            panic!("ours")
        };
        assert_eq!(
            got.signal,
            Signal::Answer {
                offer: offer.id.clone(),
                content: answer.content.clone()
            }
        );
        assert_eq!(a.open(&got).unwrap(), SDP);
    }

    #[test]
    fn presence_lives_ninety_seconds_and_freshness_is_sixty_and_thirty() {
        let (room, a, b) = pair();
        let c = a.connect(&room, 1000).unwrap();
        for (now, ok) in [(969, false), (970, true), (1060, true), (1061, false)] {
            assert_eq!(
                read(&c, room.pubkey(), b.pubkey(), now).is_ok(),
                ok,
                "now {now}"
            );
        }
        assert!(matches!(
            read(&c, room.pubkey(), b.pubkey(), 1000).unwrap(),
            Parsed::Ours(Received {
                signal: Signal::Connect { expiration: 1090 },
                ..
            })
        ));
        let d = a.disconnect(&room, 1000).unwrap();
        assert!(matches!(
            read(&d, room.pubkey(), b.pubkey(), 1000).unwrap(),
            Parsed::Ours(_)
        ));
        assert!(read(&c, Room::derive("other").pubkey(), b.pubkey(), 1000).is_err());
    }

    #[test]
    fn builders_refuse_what_readers_would_drop() {
        let (room, a, b) = pair();
        assert!(
            a.offer(&room, b.pubkey(), "not an sdp", &[5; 32], 1)
                .is_err()
        );
        assert!(
            a.offer(&room, &b.pubkey().to_uppercase(), SDP, &[5; 32], 1)
                .is_err()
        );
        let huge = format!("{SDP}a=x:{}\r\n", "y".repeat(30_000));
        assert!(a.offer(&room, b.pubkey(), &huge, &[5; 32], 1).is_err());
        assert!(
            b.answer(&room, a.pubkey(), "abc", SDP, &[6; 32], 1)
                .is_err()
        );
    }

    #[test]
    fn a_video_room_is_named_by_the_manifest_address_and_never_a_stream_room() {
        let creator = "a".repeat(64);
        let addr = format!("38504:{creator}:nfx:regtest:1:mesh-e2e");
        assert_eq!(
            video_room_id(&addr).unwrap(),
            format!("nfx/1/web/video/38504:{creator}:nfx:regtest:1:mesh-e2e")
        );
        let video = Room::video(&addr).unwrap();
        assert_eq!(
            video.pubkey(),
            Room::derive(&format!("nfx/1/web/video/{addr}")).pubkey()
        );
        assert_ne!(
            video.pubkey(),
            Room::derive("nfx/1/web/nfx:regtest:1:mesh-e2e/720p").pubkey()
        );
        let other = format!("38504:{}:nfx:regtest:1:mesh-e2e", "b".repeat(64));
        assert_ne!(video.pubkey(), Room::video(&other).unwrap().pubkey());
        for bad in [
            String::new(),
            format!("38505:{creator}:nfx:regtest:1:mesh-e2e"),
            format!("38504:{}:nfx:regtest:1:mesh-e2e", "A".repeat(64)),
            format!("38504:{creator}:nfx:regtest:1"),
            format!("nfx/1/web/video/{addr}"),
        ] {
            assert!(video_room_id(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_lower_key_offers() {
        let (_, a, b) = pair();
        assert_ne!(
            offers_to(a.pubkey(), b.pubkey()),
            offers_to(b.pubkey(), a.pubkey())
        );
        assert!(offers_to("0a", "0b"));
    }
}
