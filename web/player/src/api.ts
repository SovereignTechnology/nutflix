/**
 * The public types of the NFX web player library (`./lib.ts`). This file imports nothing,
 * so the declaration file built from it (`api.d.ts` in the library tarball) stands alone.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

/** `init()`'s options. */
export interface InitOptions {
  /**
   * Where `nfx_wasm_bg.wasm` is served. Default: `./wasm/nfx_wasm_bg.wasm` next to the
   * library's own script. A page that serves it elsewhere passes its URL here, once,
   * before anything else.
   */
  wasmUrl?: string | URL;
}

/** The current revision of a signed manifest (NFX-02 §4), verified in WASM. */
export interface ResolvedManifest {
  /** The event id (the NFX-02 §4 tie-break). */
  id: string;
  /** The manifest address, `38504:<creator>:<namespace>:<video-id>`. */
  a: string;
  author: string;
  created_at: number;
  /** `<namespace>:<video-id>`. */
  video: string;
  namespace: string;
  title: string;
  /** The hash list's sha256 (NFX-05 §2): the anchor every byte is checked against. */
  root: string;
  segs: number;
  /** The signed kind-38504 event as a relay sent it: what `open({ manifestJson })` takes. */
  event: string;
}

/** `resolveManifest()`'s options. */
export interface ResolveOptions {
  /** How long each relay gets to answer, in milliseconds. Default 8000. */
  timeoutMs?: number;
}

/**
 * An origin `open()` may play from, and the renditions it is said to serve (NFX-03 §4).
 * `watchEndpoints` reports them (`Endpoints.originSources`); a page may also write its own.
 */
export interface OriginSource {
  /** `http(s)://host[:port][/prefix]`, as `OpenCommon.origins` takes a bare string. */
  url: string;
  /**
   * **A hint, never a constraint** (it was a constraint until nfx #85): the ids of the
   * renditions whose `init` and `segment` files it is said to serve (the hash list's
   * `renditions[].id`), as its `https` endpoint's `renditions` claim them. Beacons come from
   * any key, so `open()` uses this only to order: an origin whose hint names an allowed
   * rendition is tried before one whose hint does not, and the renditions it names are asked
   * for first. It never skips an origin, and never adds or removes a level: which levels a
   * session offers is what the origin itself answers for (`OpenCommon`). Absent: no claim
   * (every rendition). Empty: a claim of none, so the origin is tried after the others.
   * Ids the hash list does not name are ignored. At most 32.
   */
  renditions?: string[];
  /**
   * Where it ranks among the session's sources (NFX-17 §4.2): 1, named by the video creator's
   * own beacon; 2, by a key the viewer rates; 3, by any other beacon (an **open** source);
   * 4, configured by the caller outside beacons, tried as a last resort. Absent: 4. The
   * session fetches every file from these, one source's bytes per file, leaving a source that
   * stalls, runs slow or sends bytes that do not verify (§4.3).
   */
  tier?: 1 | 2 | 3 | 4;
}

/**
 * Who holds which renditions of one video, by seeders' live beacons (NFX-03 §5): each
 * seeder, counted by its key, by its newest unexpired beacon only, at most 64 of them (as
 * `Endpoints`). A seeder holds the renditions its `iroh` endpoints have a ticket for, and
 * those its `webrtc` and `https` endpoints name in `renditions`; such an endpoint without
 * `renditions` holds every rendition. Only these three endpoint types count, whether or not
 * this page can reach them: it is a hint about where the swarm is, for ranking. Which
 * levels a session offers is `open()`'s rule (`OpenCommon.renditions`).
 *
 * Keys are cheap, so a count is a hint, never proof of how many hosts hold the bytes.
 */
export interface RenditionAvailability {
  /** How many seeders hold at least one rendition (or every one). */
  seeders: number;
  /** Of those, how many hold every rendition: a rendition no seeder names has this many. */
  all: number;
  /**
   * Each rendition id some seeder names, with how many seeders hold it (the `all` ones
   * included), most-held first, ties in the order first heard. At most 32 ids of at most 64
   * characters each (a seeder's first 32 count), never `meta` (NFX-03 §4). An id here may
   * be one the video's hash list does not have: beacons come from any key.
   */
  renditions: { id: string; seeders: number }[];
}

/**
 * What seeders' live beacons (NFX-03, kind 20464) name for one video: the newest unexpired
 * beacon of each seeder counts, and nothing else. Endpoints are hints, never trust: every
 * byte is still checked against the signed anchor.
 */
export interface Endpoints {
  /**
   * `https://host[:port][/prefix]` origin bases (NFX-05 §6), at most 32, in NFX-17 §4.2's
   * tiers: those the creator's own beacon names first; how many keys name one never ranks it.
   * `originSources` is the same list with what beacons claim each origin serves; give
   * `open()` either (it asks each origin what it holds).
   */
  origins: string[];
  /**
   * `origins` again, in the same order, each with the renditions beacons claim it serves,
   * as `open()`'s `origins` takes them. When several seeders name one origin, the claim is
   * only what every one of them says it serves. That is a hint (`OriginSource.renditions`):
   * since nfx #85 `open()` asks the origin itself which renditions it holds, so a beacon
   * from any key, narrowing or lying, can change the order in which origins are tried but
   * can neither make `open()` skip an origin that serves the allowed renditions nor make
   * it offer a level the origin does not serve.
   */
  originSources: OriginSource[];
  /** `wss://` trackers from `webrtc` endpoints (NFX-10 §2), at most 4, most-named first. */
  trackers: string[];
  /**
   * The STUN servers NFX-10 §1's rules pick for a page with none of its own and no relay's
   * (`selectStun([], [], stunCreator)`), as `stun:<ip>:<port>` URLs, at most 4: those of
   * `stunCreator` on a port of 1024 or above. A page with servers of its own calls
   * `selectStun(own, [], stunCreator)` instead (its relays' come in through
   * `NostrSignaling.relayStun`). Such a server learns each viewer's address; the video's
   * creator chose it.
   */
  stunServers: string[];
  /**
   * The STUN servers the video's creator names (NFX-10 §1): the `stun` endpoint of its own
   * live beacon (one its creator key signed), in its order, as `stun:<ip>:<port>` URLs of
   * global unicast addresses only, at most 4. No other key's beacon and no STUN service
   * announcement adds to it: keys are free, so how many name a server proves nothing.
   */
  stunCreator: string[];
  /**
   * The STUN servers each live beacon's seeder names, the creator's included, in the order
   * first heard, at most 4 per seeder: what `NostrSignaling.stunFallback` may draw on. Never
   * an announcement's.
   */
  stunSeeders: SeederStun[];
  /** How many seeders' beacons these come from. */
  seeders: number;
  /** Which renditions those seeders hold, and how many hold each. */
  availability: RenditionAvailability;
}

/** The STUN servers one seeder's live, verified beacon names (`Endpoints.stunSeeders`). */
export interface SeederStun {
  /** The key that signed the beacon. */
  seeder: string;
  /** `stun:<ip>:<port>` URLs of global unicast addresses, at most 4. */
  urls: string[];
  /** When the beacon expires (unix seconds); after it, this names nothing. */
  expiration: number;
}

/**
 * The fallback for when a session's STUN fails (NFX-10 §1), for `NostrSignaling`.
 *
 * Once a gathering with the session's `iceServers` ends with no server-reflexive candidate
 * (with no `iceServers` at all, that is every gathering), a later connection to a peer also
 * asks one STUN server per seeder, on that connection only, if a live beacon of this video
 * names it and its IP address is among the candidates of an SDP that same peer has sent. A
 * session key says nothing of who signed a beacon (NFX-10 §6.4), so the address is the test:
 * the ICE agent is sent to it anyway, and no other party learns the viewer's address. So the
 * first attempt with a peer never uses it when this session offers (the answer is what names
 * the address); a retry does. Never a server only an announcement names; always global
 * unicast, on a port of 1024 or above; at most 4 STUN servers in the whole session,
 * `iceServers` included.
 */
export interface StunFallback {
  /** The page's own STUN URLs, 0 to 4, each among `iceServers`. */
  own: string[];
  /** The seeders' servers now, read at each new connection: `() => endpoints.stunSeeders`. */
  seeders: () => readonly SeederStun[];
}

/**
 * STUN at the relays a session signals through (NFX-10 §1), for `NostrSignaling`.
 *
 * When a session starts, it reads the NIP-11 document of each of its relays whose host may
 * be asked (`relayStunUrl`: no IP address that is not global unicast, no `localhost`), in
 * parallel with connecting to them (`fetchRelayInfo`: at most 3 s and 64 KiB each, once per
 * session). A relay whose `nfx.kinds` lists 25050 and whose `nfx.stun_port` is 1024 to 65535
 * names `stun:<host of its URL>:<stun_port>`. The relay already sees the viewer's address on
 * its WebSocket, so its STUN server learns only the viewer's UDP port, and when.
 *
 * Each new peer connection then asks, in this order, each once: the session's `iceServers`
 * that are its own (`own`), the servers its relays named so far (in the order of `relays`),
 * and its other `iceServers` (the creator's). A server joins only while the session has
 * asked fewer than 4 in all (the fallback's included), and nothing waits for a document: one
 * that comes late counts from the next connection, if there is room. So a page that gives 4
 * `iceServers` and whose first connection starts before its relays answer asks no relay's.
 *
 * A viewer who reaches relays through a proxy, a VPN or Tor, which hides the address from
 * the relay, must not use this: the STUN request goes around the proxy and tells the relay
 * the address. A page cannot detect that; one whose users may do it leaves this off, or lets
 * them turn it off. The page's Content-Security-Policy must allow `connect-src` to the
 * relays' `https:` URLs (`http:` for `ws:`), or the documents are not read and nothing changes.
 */
export interface RelayStun {
  /** The page's own STUN URLs, 0 to 4, each among `iceServers`: these come first. */
  own: string[];
}

/** What `parseRelayInfo` keeps of a relay's NIP-11 document. */
export interface RelayInfo {
  /** Its `nfx` object (NFX-04 §3), or null when it has none, or none that is an object. */
  nfx: RelayNfx | null;
}

/**
 * A relay's NIP-11 `nfx` object (NFX-04 §3), read defensively: a field that is missing or
 * not of its type is left out, a list keeps only the entries of its type, and nothing else
 * of the object is kept.
 */
export interface RelayNfx {
  /** NFX namespaces it serves: strings of at most 128 characters, at most 64, each once. */
  networks?: string[];
  /** The kinds it admits: integers 0 to 65535, at most 256, each once. */
  kinds?: number[];
  /** Its roles (`catalog`, `availability`, `signaling`, `stun`, …): as `networks`. */
  roles?: string[];
  /** The UDP port its URL's host answers STUN on: an integer 1024 to 65535 only. */
  stun_port?: number;
}

/** How `fetchRelayInfo` asks. */
export interface RelayInfoOptions {
  /** Give up after this long (ms), body included. Default 3000. */
  timeoutMs?: number;
  /** Aborting it gives up at once. */
  signal?: AbortSignal;
}

/** One rendition as hls.js parsed it from the master playlist. */
export interface Level {
  /** What `setLevel()` takes. */
  index: number;
  /**
   * The rendition id (the hash list's `renditions[].id`), by the content name of the
   * level's playlist (NFX-10 §2), never by its bitrate or size.
   */
  id: string;
  width: number;
  height: number;
  bitrate: number;
}

/** A file the player refused: its bytes did not match the hash list, or it is not on it. */
export interface Rejection {
  /** The sha256 the hash list names for that URL, or null if it names none. */
  sha256: string | null;
  url: string;
  why: string;
}

/** The NFX-10 browser mesh's counters. */
export interface MeshStats {
  /** The signaling kind in use. */
  signaling: Signaling['kind'];
  /** Its trackers, for the `trackers` kind. */
  trackers: string[];
  /** Its relays, for the `nostr` kind. */
  relays: string[];
  swarms: { rendition: string | null; swarm: string }[];
  /** Segment bytes as they arrived, by where from: the origin over HTTP, or peers. */
  bytes: { http: number; p2p: number };
  /** Segment bytes sent to peers. */
  uploaded: number;
  /** Every peer connection made since the session started (never goes down: `connected` does). */
  peers: number;
  /** `<http|p2p>:<url>` of each segment a validator refused. */
  rejected: string[];
  /** Peer connections open now, across the session's swarms. */
  connected: number;
  /** Segments loaded whole, by where from. */
  segments: { http: number; p2p: number };
  /**
   * Each peer this session has exchanged a connection or bytes with (`MeshPeer`): open
   * connections first, then most bytes. At most 64; a peer that closed is the first to go.
   */
  peerList: MeshPeer[];
  /** The Nostr kind's signaling counters, and how many of its relay sockets are open; null for trackers. */
  signal: { open: number; sent: number; received: number; offers: number; answers: number } | null;
  /** Where this session takes its segments from (`OpenCommon.segmentSource`). */
  source: SegmentSource;
  /**
   * Segments fetched over HTTPS under `peers-then-https`: each is a rescue, a segment peers
   * did not deliver in time. Always 0 under the other two.
   */
  rescues: number;
  /** Whether playback is waiting, right now, for a peer to deliver the segment it needs. */
  waiting: boolean;
  /**
   * Whether this browser's WebRTC can reach a peer at all (`probeWebRtc`): `ok` once it has
   * gathered a UDP candidate, `blocked` when it gathered none (WebRTC is switched off, or
   * kept to a proxy, by the browser's settings or an extension), `unknown` until the check
   * ends.
   */
  webrtc: 'unknown' | 'ok' | 'blocked';
  /**
   * Milliseconds from the session's start to its first peer connection, to its first
   * segment from a peer, and to its first segment from anywhere; null until each happens.
   */
  startup: { peerMs: number | null; peerSegmentMs: number | null; segmentMs: number | null };
  /**
   * The file channel (NFX-10 §6.10), with Nostr signaling: start-up files from peers. Null
   * with tracker signaling. (Optional only for readers of older stats.)
   */
  files?: FileChannelStats | null;
}

/**
 * Where a session with a mesh takes its files from (NFX-10 §1, §7.3). Media segments come
 * from peers over p2p-media-loader; start-up files (the hash list, playlists and inits) from
 * peers over the file channel, which a session has with Nostr `signaling` when it opens with
 * peers first or only (`OpenCommon.origins` says when it asks them), and otherwise over HTTPS.
 *
 * - `https-first` (the default): the origin first for what playback needs next, peers for
 *   the rest; start-up files over HTTPS (from peers only for a session with no origin).
 * - `peers-then-https`: peers first. A segment comes over HTTPS only as a rescue
 *   (`MeshStats.rescues`, the `rescue` event): when no connected peer holds it once peers
 *   have had `peerWaitMs` to connect, or when a peer holds it but playback is about to need
 *   it and has asked for it for `peerWaitMs`. A start-up file likewise: over HTTPS only once
 *   peers have had their wait for it.
 * - `peers-only`: never HTTPS for a segment, and, for a session with the file channel, for
 *   no file at all: no start-up file and no question of what an origin holds. Its origins are
 *   kept for a later `setSegmentSource`. With no peer to deliver one, playback waits (the
 *   `waiting` event) for as long as it takes; nothing fails.
 */
export type SegmentSource = 'peers-then-https' | 'peers-only' | 'https-first';

/**
 * One mesh peer, as the engine knows it. Its id and `via` come from the network (a peer or
 * a tracker chose them): show them as text only.
 */
export interface MeshPeer {
  /**
   * The engine's id for it: for the Nostr kind, the peer's session key (64 hex, fresh each
   * session, never a user's key); for trackers, its WebTorrent peer id (nutflixd's bridge uses
   * the prefix `-NX0100-`, which anyone can copy). Non-printable characters become `?`; at
   * most 64 characters.
   */
  id: string;
  /** Where it was found: the tracker's URL, or `nostr:` and the relays. At most 256 characters. */
  via: string;
  /** Segment bytes received from it, as they arrived. */
  down: number;
  /** Segment bytes sent to it. */
  up: number;
  /** Segments it delivered whole. */
  segments: number;
  /** Whether a connection to it is open now. */
  connected: boolean;
  /** When it last connected, and when bytes last moved either way (ms since the epoch; 0: never). */
  since: number;
  last: number;
}

/**
 * Where an open mesh peer's connection goes, by the browser's own statistics of its selected
 * ICE candidate pair (`Session.addresses()`). One per peer: a peer connected in several swarms
 * (renditions) is reported by its first open connection.
 *
 * **These are other viewers' IP addresses.** A page shows them only when its user asks,
 * and never logs, stores or sends them.
 */
export interface PeerAddress {
  /** `MeshPeer.id`. */
  id: string;
  /**
   * The remote candidate's address as the browser reports it: an IP address, an mDNS
   * `.local` name (a browser on the same network hiding its LAN address), or `''` when the
   * browser does not reveal it (some report none for a peer-reflexive candidate).
   */
  address: string;
  port: number | null;
  /** The remote and local candidate types: `host`, `srflx`, `prflx` or `relay`; `''` unknown. */
  remoteType: string;
  localType: string;
  /** `udp` or `tcp`; `''` unknown. */
  protocol: string;
  /**
   * `relayed` when either candidate is a TURN relay, `direct` when a pair is selected and
   * neither is, `unknown` when none is selected yet.
   */
  path: 'direct' | 'relayed' | 'unknown';
  /** The pair's current round-trip time in milliseconds, when the browser has measured it. */
  rttMs: number | null;
}

/**
 * How the viewers of a swarm find each other and exchange WebRTC offers, answers and ICE
 * candidates (NFX-10 §1): peer discovery plus the exchange, kept apart from playback.
 *
 * Two kinds: WebTorrent trackers, and Nostr (NFX-10 §6), which needs no tracker at all.
 * `open()` refuses a kind it does not implement.
 */
export type Signaling = TrackerSignaling | NostrSignaling;

/** Signaling through WebTorrent trackers (NFX-10 §1), which relay SDP only, never segments. */
export interface TrackerSignaling {
  kind: 'trackers';
  /** `wss://`, or `ws://` on a loopback host; 1 to 4. */
  urls: string[];
}

/**
 * Signaling over Nostr (NFX-10 §6): ephemeral kind-25050 events through ordinary relays,
 * with no tracker. Each session has a fresh random key, never a user's, and signs every
 * event when it sends it; offers and answers are NIP-44 encrypted to their receiver, so
 * relays see room and session keys and timing, not the SDP. Peers still see each other's
 * IP addresses once they connect, as with trackers.
 */
export interface NostrSignaling {
  kind: 'nostr';
  /**
   * `wss://`, or `ws://` on a loopback host; 1 to 8. Every event goes to all of them,
   * and each event is taken once whichever relays deliver it. A scoped relay (NFX-04)
   * refuses kind 25050 unless its NIP-11 `nfx.kinds` lists it: name general relays, and
   * such scoped relays beside them.
   */
  relays: string[];
  /**
   * Which of a peer's ICE candidates this session's ICE agent may try (`RemoteCandidates`).
   * Default `all`.
   */
  remoteCandidates?: RemoteCandidates;
  /** Off unless given: what to try when this session's own STUN fails (`StunFallback`). */
  stunFallback?: StunFallback;
  /** Off unless given: ask the STUN servers the relays name for themselves (`RelayStun`). */
  relayStun?: RelayStun;
}

/**
 * Which candidates of a peer's SDP (its offer or answer) reach `setRemoteDescription`.
 *
 * - `all` (the default): every candidate, as the peer wrote it.
 * - `global`: only UDP candidates at global unicast IP addresses, at most 16 per SDP (the
 *   first, in SDP order), for a page that must not let a stranger's SDP point its ICE
 *   agent's connectivity checks at the user's LAN, loopback, router or a cloud metadata
 *   address (a desktop renderer: nutflix-pear ADR 0023 rule 5). Dropped: private, shared
 *   (CGNAT), loopback, link-local, documentation, benchmarking, multicast and reserved
 *   IPv4; IPv6 outside 2000::/3 and in 2001:db8::/32; mDNS (`.local`) and other names; TCP;
 *   and any candidate line not in the strict form `filterRemoteSdp` reads. Every other line
 *   (`a=end-of-candidates` included) is kept as it is. An SDP left with no candidate is still
 *   applied, and that connection fails; the session goes on fetching from its origin.
 *   A browser peer behind a NAT is still reached through its server-reflexive candidate,
 *   and one on the same LAN, which offers only mDNS host candidates, is not.
 */
export type RemoteCandidates = 'all' | 'global';

/** What `onEvent` hears. Nothing is delivered after `destroy()`. */
export type PlayerEvent =
  | { type: 'log'; message: string }
  /**
   * An origin served a hash list that verified and answered for at least one allowed
   * rendition, and is used (`ok`); or it was not (`why`: no hash list that verifies, or no
   * allowed rendition's init answered, with each rendition's answer).
   */
  | { type: 'origin'; origin: string; ok: boolean; why?: string }
  | { type: 'verified'; sha256: string; url: string }
  | ({ type: 'rejected' } & Rejection)
  | { type: 'levels'; levels: Level[] }
  | { type: 'playing' }
  /**
   * The mesh cannot work in this browser: its WebRTC gathered no UDP candidate (`why` says
   * what the check found). Sent at most once. Under `peers-then-https` every segment then
   * comes over HTTPS at once; under `peers-only` nothing can play.
   */
  | { type: 'mesh'; state: 'blocked'; why: string }
  /**
   * Playback is waiting for a peer to deliver a segment (`segmentSource` other than
   * `https-first`): `no-peer` when none is connected, `slow` when those connected have not
   * delivered it. `resumed` follows when it arrives.
   */
  | { type: 'waiting'; reason: 'no-peer' | 'slow'; peers: number }
  | { type: 'resumed' }
  /** A segment came over HTTPS under `peers-then-https`: peers did not deliver it in time. */
  | { type: 'rescue'; url: string }
  /** Keeping (`OpenCommon.keep`) changed state (`KeepStats.state`); `why` says what happened. */
  | { type: 'keep'; state: KeepState; why?: string }
  /** A fatal hls.js error (playback has stopped), or a refused `play()`. */
  | { type: 'error'; message: string };

/** `MeshStats.files`: start-up files over the file channel, so far. */
export interface FileChannelStats {
  /** Peers with a file channel whose `hello` said they serve files, now. */
  peers: number;
  /** Files they delivered that verified. */
  files: number;
  /** Their bytes. */
  bytes: number;
  /** Whether the session is in the video room (NFX-10 §6.9; `open()` was given the manifest). */
  videoRoom: boolean;
}

/**
 * What `open()` plays, from where, and how.
 *
 * **Which levels a session offers** (NFX-10 §1, NFX-03 §5; nfx #85). The session takes
 * each file from any source it knows, one source's bytes per file (NFX-17 §4.3), and asks
 * one origin at a time what it holds. `open()` tries `origins` in order, except that an
 * origin whose `OriginSource.renditions` hint names none of the allowed renditions is tried
 * after the others. On each, once its hash list has verified, it **asks the origin** which
 * of the allowed renditions (`renditions`, or every rendition of the hash list; at most 32,
 * those the hint names first) it holds: for each, it fetches the rendition's media
 * playlist, verifies it, and sends a `GET` for the init it names (NFX-05 §3), reading at
 * most 64 KiB of the answer. These run in parallel, 6 at a time, and all of one origin's
 * together get 8 s. A rendition is held when its init answers `200` (or `206`); anything
 * else, or no answer in time, and it is not. The first origin that holds at least one
 * allowed rendition is used (one that holds none, or whose hash list does not verify, is
 * skipped, with an `origin` event saying why), and the session's levels are the allowed
 * renditions it holds. So the cost is a playlist and an init per allowed rendition per
 * session, both of which hls.js would fetch anyway for the level it plays (they are
 * immutable, so the HTTP cache usually answers the second time).
 *
 * Beacon claims never remove an origin or a level: a beacon from any key can only change
 * the order above. And a level is never offered whose segments no source can deliver: the
 * mesh never adds a level, since a segment peers do not deliver in time comes over HTTP
 * from the session's sources (or, under `segmentSource` `peers-only`, is waited for), so a
 * rendition the answering origin does not hold could have no source. hls.js is told of no
 * other level: the master playlist it reads is cut to those renditions' variants, matched
 * by playlist content name (NFX-10 §2), and a level outside them stops the session with an
 * `error` event before any segment is fetched.
 */
export interface OpenCommon {
  /**
   * Origin bases (NFX-05 §6) to try in order (above): `http(s)://host[:port][/prefix]`, no
   * query, fragment or credentials. A bare string makes no claim; an `OriginSource` names
   * the renditions it is said to serve, as a hint (`Endpoints.originSources` are such).
   * Either way `open()` asks the origin what it holds.
   *
   * **Peers first, from the manifest** (NFX-10 §§6.9-6.10, §7.3). With Nostr `signaling`, which
   * start-up files (hash list, playlists, inits) are asked of peers on the file channel follows
   * `segmentSource`:
   *
   * - `peers-then-https`: every one, before any origin; an origin gets a file only once peers
   *   have had `peerWaitMs` for it, or have failed it (with no peer at all, once `peerWaitMs`
   *   has passed since the session began).
   * - `peers-only`: every one, and never an origin: neither a start-up file nor the question
   *   above of what it holds. The origins are kept for a later switch (`setSegmentSource`).
   *   A bare `root` names no video room, so such a session meets no peer before it holds the
   *   hash list, and `open()` rejects: give `manifestJson`.
   * - `https-first`: none; they come from the origins as above. A session with no origin is
   *   `peers-only` whatever it was given.
   *
   * Given `manifestJson` too, the session joins the video's video room and finds those peers
   * from the manifest alone, and `origins` may be empty: `open()` then waits for peers (until
   * `signal` aborts), logging that it waits. It does under `peers-only` too, origins or not,
   * and rejects at once when the browser's WebRTC is found blocked. Levels then are the
   * renditions peers' `have` names, each once its playlist and init have verified; under
   * `peers-then-https` the origins' answers above count only when no peer confirms one within
   * the 8 s.
   */
  origins: (string | OriginSource)[];
  /**
   * The renditions the session may play, by id (the hash list's `renditions[].id`), in the
   * caller's order of preference: 1 to 32 distinct ids, each one the hash list has.
   * Default: every rendition. `open()` refuses an empty or malformed list with a
   * `TypeError` before it fetches anything, and an id the hash list lacks with a
   * `RangeError` once the hash list has verified, leaving nothing running either way.
   * Levels are cut to these (and to what the origin answers that it holds, above); hls.js's
   * ABR then picks freely among them, starting on the first of them the origin holds unless
   * `level` says otherwise. Only these are asked for, so naming one rendition costs one
   * probe.
   */
  renditions?: string[];
  /**
   * How mesh peers find each other (`Signaling`). None (the default) means no mesh:
   * every byte comes from the origin. With it, the viewer also uploads verified segments
   * to other viewers, and the signaling service and those peers see the viewer's IP
   * address.
   */
  signaling?: Signaling;
  /**
   * STUN servers for the mesh (`stun:` or `stuns:` URLs only), at most 4. Default none.
   * A page may add those the video's creator names to its own (the `stun` endpoint of the
   * creator's beacon, NFX-10 §1): `selectStun(own, [], endpoints.stunCreator)` applies the
   * rules every NFX client uses. Those its relays name come in through Nostr signaling's
   * `relayStun`, which puts them between the two, at most 4 in all.
   */
  iceServers?: RTCIceServer[];
  onEvent?: (event: PlayerEvent) => void;
  /** Aborting it cancels `open()`, or destroys the session once open. */
  signal?: AbortSignal;
  /** Start playing once the master playlist is parsed. Default true. */
  autoplay?: boolean;
  /**
   * Pin this level once the master playlist is parsed (test knob): an index into the
   * session's levels (`Session.levels`, after `renditions` and the origin's answers have
   * cut them, in hls.js's order), not into the master playlist. It turns ABR off and
   * overrides the start `renditions` would give; past the last level it is ignored.
   */
  level?: number;
  /**
   * Seconds ahead of the playhead fetched over HTTP; the rest may come from peers (test
   * knob). Only with `segmentSource` `https-first`.
   */
  httpWindow?: number;
  /**
   * Where the mesh takes segments from (`SegmentSource`). Default `https-first`. The other
   * two need `signaling`: `peers-only` without it is refused with a `TypeError`, and
   * `peers-then-https` without it plays from the origin, as there is no mesh.
   */
  segmentSource?: SegmentSource;
  /**
   * How long peers get before HTTPS steps in under `peers-then-https`, in milliseconds, 0 to
   * 30000. Default 4000. It is the wait for peers to connect at the start, how long a start-up
   * file is asked of peers over the file channel before an origin is asked too, the time
   * playback must have asked for a segment a peer holds, and, as seconds of playback, how
   * close playback must be to that segment.
   */
  peerWaitMs?: number;
  /**
   * Keep what this session plays, in the page's own storage, and replay it from there (NFX-18,
   * NFX-10 §7). Off when left out: nothing is written, and nothing kept is read. See
   * `KeepOptions`.
   */
  keep?: KeepOptions;
}

/**
 * Keeping what is watched (NFX-18 §2.1, NFX-10 §7), for one session.
 *
 * Nothing is written until the session has played `minimumSeconds` of media (seconds that
 * actually played: a seek counts nothing); a session that ends sooner writes nothing, and what
 * it fetched is gone with it. From then on every file the session fetched for the video, and
 * every one it fetches later, is verified and written to `store`, under the hash list's root
 * and the file's sha256; playback never waits for a write. Not written: what did not fit in
 * the 256 MiB held in memory before that point and is not fetched again (`KeepStats.leftOut`
 * counts it). A later session of the same video
 * takes every file the store holds from there first, checked against its sha256 again on each
 * read: a copy that fails is dropped and fetched again. Nothing is fetched over HTTPS for
 * keeping: what is kept is what was played.
 */
export interface KeepOptions {
  /** From `openKeepStore()`. */
  store: KeepStore;
  /**
   * Seconds of media played before anything is written. Default 60; 30 to 3600 (NFX-18 §2.1).
   * A page served from a loopback host (tests) may go down to 1.
   */
  minimumSeconds?: number;
}

/** Why a video is kept (NFX-18 §1). This player keeps what is `watched`; `downloaded` is for a later one. */
export type KeepReason = 'watched' | 'downloaded';

/** One rendition of a kept video. */
export interface KeptRendition {
  id: string;
  /** `held`: every file NFX-18 §1 names for it is stored and verified; `filling`: some of them. */
  state: 'filling' | 'held';
  reasons: KeepReason[];
}

/** A kept video, as `KeepStore.list()` gives it. */
export interface KeptVideo {
  /** Its hash list's root. */
  root: string;
  /** The hash list's `video`. */
  video: string;
  reasons: KeepReason[];
  renditions: KeptRendition[];
  /** Bytes and files stored. */
  bytes: number;
  files: number;
  /** When it was first kept, and last played past the minimum (ms since the epoch). */
  keptAt: number;
  playedAt: number;
}

export interface KeepStoreOptions {
  /**
   * The most bytes kept, every video together: 16 MiB or more, default 2 GiB. At the cap, videos
   * kept only because they were watched go, least recently played first, never one that plays
   * (in this tab or another of the page's origin). The browser may grant less, and may clear
   * the store on its own terms.
   */
  capBytes?: number;
}

/**
 * The page's keep store (IndexedDB database `nfx-web-keep`), opened once with
 * `openKeepStore()` and given to every session that keeps (`KeepOptions.store`).
 */
export interface KeepStore {
  readonly capBytes: number;
  /** Every kept video, the most recently played first. */
  list(): Promise<KeptVideo[]>;
  /** Bytes stored, every video together. */
  usage(): Promise<number>;
  /**
   * Remove a kept video, everything of it. Every session of this page that keeps it writes
   * nothing more of it; so does a session in another tab that has written anything of it or
   * found it kept when it started. One that has not keeps it as a new video.
   */
  remove(root: string): Promise<void>;
  /** Resolves once every write queued so far has finished. */
  idle(): Promise<void>;
  /** Close the store once its writes are done; sessions opened with it keep nothing more. */
  close(): void;
}

/** What a session has kept (`Stats.keep`). */
export interface KeepStats {
  /**
   * `waiting`: not yet past the minimum, nothing written; `keeping`: past it, writing what is
   * fetched; `full`: the store is at its cap and nothing in it may be removed; `failed`: the
   * store could not be read or written; `removed`: this video was removed while it played, by
   * this page, or by another tab of its origin once this session had written anything of it or
   * found it kept when it started (seen at the session's next write).
   */
  state: KeepState;
  /** Seconds of media played, and the minimum. */
  playedSeconds: number;
  minimumSeconds: number;
  /** Files, and their bytes, this session wrote. */
  written: number;
  writtenBytes: number;
  /** Files this session read from the store, verified. */
  fromStore: number;
  /** Files read from the store that did not verify: dropped, and fetched again. */
  refused: number;
  /** The video's renditions the store holds whole. */
  held: string[];
  /**
   * Files fetched before the minimum that did not fit in the 256 MiB held in memory until it,
   * and were not fetched again since: this play does not keep them. 0 but for a play that
   * fetches that much in under the minimum.
   */
  leftOut: number;
}

export type KeepState = 'waiting' | 'keeping' | 'full' | 'failed' | 'removed';

/**
 * `open()`'s options. Either a signed manifest event, which the library verifies again
 * (NFX-02) and takes `root`, `video` and `segs` from, or a bare `root` (64 hex), with
 * optionally the manifest's `video` and `segs` to bind the hash list to.
 */
export type OpenOptions = OpenCommon &
  (
    | { manifestJson: string; root?: never; video?: never; segs?: never }
    | { manifestJson?: never; root: string; video?: string; segs?: number }
  );

/** A snapshot of one session. */
export interface Stats {
  /** `hls.js <v>`, with `+ p2p-media-loader <v>` when the mesh is on. */
  engine: string;
  /**
   * The base the session's URLs are built on: the origin whose answers chose its levels; when
   * peers chose them (NFX-10 §6.10), the first origin given. `null` when `open()` was given
   * none: the session's URLs then sit under a name that never resolves, and nothing is fetched
   * from it. It says nothing of where files come from (the keep store, peers, or, once
   * `addSources` has added an origin and HTTPS is allowed, that origin): `originBytes`,
   * `mesh.bytes`, `mesh.files` and `keep` say that.
   */
  origin: string | null;
  root: string;
  /** The video the hash list names. */
  video: string;
  /** Files checked and accepted by the player's loader (playlists, inits, HTTP segments). */
  verified: number;
  rejected: Rejection[];
  levels: Level[];
  /** The level playing, or -1 while hls.js picks. */
  level: number;
  playing: boolean;
  mesh: MeshStats | null;
  /**
   * Bytes of the files the player's own loader took from `origin` and verified: playlists
   * and inits, and segments too when there is no mesh. With a mesh, segments come through
   * it: those fetched over HTTP are `mesh.bytes.http`.
   */
  originBytes: number;
  /** hls.js's bandwidth estimate, in bits per second (its default until it has measured). */
  bandwidthEstimate: number;
  /** What the session keeps (`OpenCommon.keep`); null (or absent) when it keeps nothing. */
  keep?: KeepStats | null;
}

/** One video playing in one element. */
export interface Session {
  /**
   * The session's levels (`OpenCommon`: only renditions allowed and held by its origin, by
   * its own answers), once hls.js has parsed the master playlist (empty before).
   */
  readonly levels: Level[];
  /** Play `index` from now on, or -1 to let hls.js pick. */
  setLevel(index: number): void;
  /**
   * Sources heard of while the session plays (bare bases or `OriginSource`s, as `origins`):
   * the session keeps every source it knows and adds these (NFX-17 §4.3).
   */
  addSources(list: readonly (string | OriginSource)[]): void;
  /**
   * Take segments from `source` from now on (`SegmentSource`; `stats().mesh.source` says
   * which is in use). An HTTPS download under way is never interrupted, and is counted as
   * what it began as (a rescue or not). Going to `peers-only` stops every further request to
   * an origin for a segment, so playback waits (`waiting`) whenever no peer delivers. Going
   * back to `peers-then-https` puts the rescue rule in force at once, for a segment a peer is
   * still sending too: one playback is about to need, and has asked for the whole wait, is
   * then taken over HTTPS in the peer's place. The fetch windows change with the source; the
   * cap on what the engine keeps does not: it is set when the session opens (512 MiB with
   * peers first) and the engine reads it only then, so a session opened `https-first` keeps
   * the engine's own cap after a switch. Throws a `TypeError` for a
   * value `open()` would refuse. A session without a mesh has nothing to change: it throws
   * for `peers-only` and ignores the others. A session opened with no origin is `peers-only`
   * whatever it was given, and ignores a switch to another source until `addSources` adds an
   * origin. Start-up files follow the switch in a session with the file channel
   * (`OpenCommon.origins`): under `peers-only` it starts no new request to an origin for any
   * file, neither the HTTPS rescue of a file whose turn comes after the switch nor a second
   * origin joining a request already under way, which is let finish. Back under
   * `peers-then-https` an origin may rescue one again, a rescue held back at the switch
   * included, and an origin resting after its failures joins once its rest is over. A session without it (opened
   * `https-first`, or with trackers) takes them over HTTPS whatever the source.
   */
  setSegmentSource(source: SegmentSource): void;
  stats(): Stats;
  /**
   * Where each open mesh peer's connection goes (`PeerAddress`, one per peer), read from the
   * browser's `getStats()` when called, and only then. Empty without a mesh, or once destroyed.
   * At most 64. These are other viewers' IP addresses: call it only when the user asks to see
   * them.
   */
  addresses(): Promise<PeerAddress[]>;
  /**
   * Stop everything this session started: hls.js and its worker, the p2p loader, its
   * tracker or relay sockets and peer connections, and the element's media source.
   * Idempotent.
   */
  destroy(): void;
}

/**
 * `watchEndpoints`'s result: call it to stop; `delivered(url)` tells it an origin delivered a
 * file; `ask()` asks the video's seeders to answer at once (NFX-17 §4), when the watch was
 * made with `ask: true`. Call `ask()` when the viewer presses Play, not when a page opens.
 */
export type EndpointWatch = (() => void) & { delivered(url: string): void; ask(): void };

export interface WatchOptions {
  /**
   * Ask seeders when `ask()` is called (NFX-17): one public event per wait, signed by a
   * throwaway key, that says which video is starting. Off: nothing is ever published.
   */
  ask?: boolean;
}
