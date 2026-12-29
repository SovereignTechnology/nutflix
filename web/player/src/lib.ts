/**
 * The NFX web player as a library. A page (the test player, ./player.ts, or another
 * client) calls, in order:
 *
 * - `init({ wasmUrl })`: load nfx-proto's WASM verifier once;
 * - `resolveManifest(a, relays)`: the current signed manifest of a video (NFX-02), over
 *   Nostr, with deletions applied (NFX-02 §6);
 * - `watchEndpoints(a, namespace, relays, onChange)`: origins, trackers and STUN servers
 *   named by seeders' live beacons (NFX-03, NFX-10 §1), validated and capped;
 *   `selectStun(own, relays, creator)` picks a session's STUN servers by NFX-10 §1's rules:
 *   its own, then those its relays name for themselves, then those the video's creator names
 *   (`fetchRelayInfo` and `relayStunUrl` read a relay's; Nostr signaling's `relayStun` does
 *   it for a session);
 * - `open(videoElement, options)`: verify the manifest again, fetch the hash list from the
 *   first origin whose copy verifies and that answers for an allowed rendition's init (the
 *   origin is asked; beacons' claims only order the asking), and play with hls.js behind a
 *   loader that checks every playlist, init and segment against it before hls.js sees a
 *   byte. With a `signaling` (WebTorrent trackers, or Nostr relays with no tracker: NFX-10
 *   §6), the NFX-10 browser mesh (p2p-media-loader) joins in, its segments checked the same
 *   way. `destroy()` stops all of it.
 * - `openKeepStore({ capBytes })`, then `open(el, { ..., keep: { store } })`: keep what is
 *   watched past a minimum in the page's own storage and replay it from there first (NFX-18,
 *   NFX-10 §7; ./keep/).
 *
 * Nothing here reads the page's URL or DOM beyond the element it is given, and nothing
 * here keeps state between sessions but the loaded WASM module, and the keep store a page
 * opens and passes in.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */
import Hls, {
  type HlsConfig,
  LoadStats,
  type Loader,
  type LoaderCallbacks,
  type LoaderConfiguration,
  type LoaderContext,
  type LoaderStats,
} from 'hls.js';
import { HlsJsP2PEngine } from 'p2p-media-loader-hlsjs';

import { sha256Hex, verifyManifest } from '../out/wasm/nfx_wasm.js';
import type {
  EndpointWatch,
  Endpoints,
  InitOptions,
  KeepOptions,
  KeepStore,
  KeepStoreOptions,
  Level,
  MeshStats,
  OpenOptions,
  OriginSource,
  PeerAddress,
  PlayerEvent,
  Rejection,
  RelayInfo,
  RelayInfoOptions,
  RemoteCandidates,
  ResolveOptions,
  ResolvedManifest,
  SegmentSource,
  Session,
  Signaling,
  Stats,
  SeederStun,
  WatchOptions,
} from './api';
import {
  MAX_ICE_SERVERS as ENDPOINTS_MAX_ICE_SERVERS,
  checkIceServers,
  checkOriginSources,
  checkSignaling as checkSignalingOption,
  checkStunFallbackServers,
  originBase as beaconOrigin,
  relayStunUrl as relayStunServer,
  selectStun as selectStunServers,
  selectStunFallback as selectFallbackServers,
} from './endpoints';
import { MAX_RENDITIONS as LEVELS_MAX_RENDITIONS, SetAside, type WaitMark, checkRenditions, cutMaster, originOrder, peerChoice, sameWait, sessionRenditions } from './levels';
import {
  MAX_RELAYS as MESH_MAX_RELAYS,
  MAX_TRACKERS as MESH_MAX_TRACKERS,
  type MeshTuning,
  PeerBook,
  PlayIntent,
  ReloadResume,
  SegmentBytes,
  checkSegmentSource,
  meshConfig,
  probeWebRtc,
  segmentWindows,
  relayUrl as meshRelayUrl,
  trackerUrl as meshTrackerUrl,
} from './mesh';
import { PROBE_CONCURRENCY, type Probe, type ProbeOutcome, type Selection, describe as describeProbes, initUrl, probeAll, probeStatus, selectRenditions } from './probe';
import { fetchRelayInfo as fetchNip11, parseRelayInfo as parseNip11 } from './relay-info';
import { RelayStunBook } from './relay-stun';
import { MAX_REMOTE_CANDIDATES as SDP_MAX_REMOTE_CANDIDATES, filterRemoteSdp as filterSdp } from './remote-sdp';
import { FileChannelProvider, NEW_PEER_WAIT_MS } from './file-provider';
import { NostrSignaler, type RoomClient } from './signal-nostr';
import { StunFallbackBook } from './stun-fallback';
import { resolveManifest as resolveOverRelays, watchEndpoints as watchBeacons } from './resolve';
import { canTellTabs, claimRoots, holdPlaying, openIdbBackend } from './keep/idb';
import { DEFAULT_MINIMUM_S, KeepSession, MAX_MINIMUM_S, MIN_MINIMUM_S } from './keep/session-store';
import { DEFAULT_CAP_BYTES, Keeper, MIN_CAP_BYTES } from './keep/store';
import { contentHash } from './levels';
import { SessionSources, bufferedAhead } from './session-sources';
import { capOpenHosts } from './sources';
import { Anchor, MAX_HASH_LIST_BYTES, type ManifestBinding, loadWasm } from './verify';
import { untilStartable } from './peer-start';

// Everything public is declared here or in ./api.ts, so the declaration file built from
// this one needs nothing but api.d.ts beside it.
export type * from './api';

/** Most trackers one session takes. */
export const MAX_TRACKERS: number = MESH_MAX_TRACKERS;
/** Most relays one session's Nostr signaling takes (NFX-10 §6). */
export const MAX_RELAYS: number = MESH_MAX_RELAYS;
/** The Nostr signaling kind, and the protocol identifier its events carry (NFX-10 §6). */
export const NOSTR_SIGNAL_KIND: number = 25050;
export const NOSTR_SIGNAL_PROTOCOL: string = 'nfx-mesh/1';
/** Most STUN servers one session takes. */
export const MAX_ICE_SERVERS: number = ENDPOINTS_MAX_ICE_SERVERS;
/** Most rendition ids `open()`'s `renditions`, and an `OriginSource`'s, take. */
export const MAX_RENDITIONS: number = LEVELS_MAX_RENDITIONS;

/**
 * A tracker URL a page may configure, reduced to scheme, host, port and path: `wss:`, or
 * `ws:` on a loopback host (tests). No credentials, query or fragment. `null` otherwise.
 * (Trackers from beacons must also be `wss:`; `watchEndpoints` sees to that.)
 */
export function trackerUrl(raw: string): string | null {
  return meshTrackerUrl(raw);
}

/**
 * A relay URL a session may signal through (NFX-10 §6), reduced to scheme, host, port and
 * path: `wss:`, or `ws:` on a loopback host (tests). No credentials, query or fragment.
 * `null` otherwise.
 */
export function relayUrl(raw: string): string | null {
  return meshRelayUrl(raw);
}

/**
 * `signaling` as `open()` will take it, normalised (URLs reduced, duplicates dropped), or
 * `null` for none; throws a `TypeError` for anything `open()` refuses, so a page can check
 * its settings first.
 */
export function checkSignaling(signaling: Signaling | undefined): Signaling | null {
  return checkSignalingOption(signaling);
}

/** A beacon-named origin as a plain `https://host[:port][/prefix]` base, or null. */
export function originBase(url: string): string | null {
  return beaconOrigin(url);
}

/**
 * The STUN servers a session uses (NFX-10 §1), as `stun:` URLs for `iceServers`, at most 4:
 * the page's own (`own`) first; then those the relays it signals through name for themselves
 * (`relays`: `relayStunUrl` of each, in the order of the relays); then those the video's
 * creator names (`watchEndpoints`'s `stunCreator`: the `stun` endpoint of the creator's own
 * live beacon), global unicast, on a port of 1024 or above; each once. No other key's beacon
 * adds a server, however many keys name it, and no STUN service announcement does. Every NFX
 * client picks by these rules, so Nostr never makes a viewer ask more than 4 STUN servers, or
 * one that neither the creator nor one of its relays named. Each server learns the viewer's
 * address: a page that must not tell the creator's servers who watches passes `[]` as
 * `creator`. A session with Nostr signaling's `relayStun` applies the relays' part itself,
 * with each relay's document as it comes; a page passes `selectStun(own, [], creator)` to
 * `open()` then.
 */
export function selectStun(own: readonly string[], relays: readonly string[], creator: readonly string[]): string[] {
  return selectStunServers(own, relays, creator);
}

/**
 * The NIP-11 document of `relay` (a `wss:` or `ws:` URL), read as NIP-11 says (a `GET` of the
 * relay's URL with `https:` for `wss:`, `http:` for `ws:`, and `Accept:
 * application/nostr+json`), and what `parseRelayInfo` keeps of it; null on any failure (no
 * answer within `timeoutMs`, default 3 s; a status other than 200; a redirect; over 64 KiB; not
 * JSON; not an object). Never rejects. Nothing is cached: call it once per relay per session.
 * The page's Content-Security-Policy must allow `connect-src` to that URL.
 */
export function fetchRelayInfo(relay: string, options: RelayInfoOptions = {}): Promise<RelayInfo | null> {
  return fetchNip11(relay, options);
}

/**
 * What a reader keeps of a relay's parsed NIP-11 document: its `nfx` object (NFX-04 §3), every
 * field checked (`RelayNfx`). Null when `doc` is not a JSON object.
 */
export function parseRelayInfo(doc: unknown): RelayInfo | null {
  return parseNip11(doc);
}

/**
 * The STUN server a relay names for itself (NFX-10 §1), as a `stun:` URL, or null:
 * `stun:<host of relay>:<stun_port>` when its NIP-11 `nfx.kinds` lists 25050 and its
 * `nfx.stun_port` is 1024 to 65535. The host must not be an IP address that is not global
 * unicast, `localhost`, or a name under `.localhost`. The relay sees the viewer's address on
 * its WebSocket already: its STUN server learns only the viewer's UDP port. Not for a viewer
 * who hides its address from the relay (a proxy, a VPN, Tor).
 */
export function relayStunUrl(relay: string, info: RelayInfo | null): string | null {
  return relayStunServer(relay, info);
}

/**
 * The fallback when no STUN server a client asks returned a mapping (NFX-10 §1), as a pure
 * function: the servers it may also ask, each with its seeder. Nothing once one of those it
 * asks (`own` and `inUse`) returned a mapping (`mapped` true); a client that asks none (both
 * empty) may fall back too. Then at most one per seeder of `seeders` (`Endpoints.stunSeeders`,
 * never an announcement): global unicast, on a port of 1024 or above, not asked yet, whose IP
 * address is in `signaling` (the candidate addresses of the peers it is signaling with), at
 * most 4 STUN servers in all. `open()` applies it for you when Nostr signaling is given
 * `stunFallback`.
 */
export function selectStunFallback(
  own: readonly string[],
  inUse: readonly string[],
  mapped: boolean,
  seeders: readonly Pick<SeederStun, 'seeder' | 'urls'>[],
  signaling: readonly string[],
): { seeder: string; url: string }[] {
  return selectFallbackServers(own, inUse, mapped, seeders, signaling);
}

/** Most candidates `remoteCandidates: 'global'` keeps from one SDP. */
export const MAX_REMOTE_CANDIDATES: number = SDP_MAX_REMOTE_CANDIDATES;

/**
 * A peer's SDP cut to the candidates `mode` lets an ICE agent try (`RemoteCandidates`), as
 * `open()` applies it with Nostr signaling's `remoteCandidates`: `all` returns it as it is;
 * `global` keeps at most `MAX_REMOTE_CANDIDATES` UDP candidates at global unicast addresses,
 * in the strict form browsers write, and every other line byte for byte. Pure, and never
 * throws for an SDP left with no candidate; throws a `TypeError` for another mode.
 */
export function filterRemoteSdp(sdp: string, mode: RemoteCandidates): string {
  return filterSdp(sdp, mode);
}

/** The mesh engine: p2p-media-loader-core 4.0.0 built from its source with web/player/engine's patch. */
const P2P_ENGINE = 'p2p-media-loader 4.0.0 (nfx engine patch)';

/** Load the WASM verifier (once). Every other call waits for it; call this first. */
export async function init(options: InitOptions = {}): Promise<void> {
  await loadWasm(options.wasmUrl);
}

/**
 * Open the page's keep store (NFX-18, NFX-10 §7): IndexedDB database `nfx-web-keep` of the
 * page's origin, at most `capBytes` (default 2 GiB, at least 16 MiB). Open it once and pass it
 * to every session that keeps (`OpenCommon.keep`). Rejects where the browser gives the page no
 * IndexedDB (some private windows): the page then plays without keeping.
 */
export async function openKeepStore(options: KeepStoreOptions = {}): Promise<KeepStore> {
  const cap = options.capBytes ?? DEFAULT_CAP_BYTES;
  if (!(Number.isSafeInteger(cap) && cap >= MIN_CAP_BYTES)) throw new TypeError(`nfx: capBytes must be a whole number of bytes, at least ${MIN_CAP_BYTES}`);
  // Two tabs that cannot tell each other what they play would delete from under each other.
  if (!canTellTabs()) throw new Error('nfx: keeping needs Web Locks, which a browser gives to secure contexts only');
  await loadWasm();
  const backend = await openIdbBackend();
  return new Keeper(backend, cap, { sha256: sha256Hex, now: () => Date.now(), claim: claimRoots, hold: holdPlaying });
}

/** Whether the page is served from a loopback host (tests), where a keep minimum below 30 s is allowed. */
function loopbackPage(): boolean {
  return typeof location !== 'undefined' && ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);
}

/** `keep` as `open()` takes it, or null; throws a `TypeError` for anything it refuses. */
function checkKeep(keep: KeepOptions | undefined): { store: Keeper; minimumSeconds: number } | null {
  if (keep === undefined) return null;
  const store: unknown = typeof keep === 'object' && keep !== null ? keep.store : undefined;
  if (!(store instanceof Keeper)) throw new TypeError('nfx: keep.store must be a store from openKeepStore()');
  const floor = loopbackPage() ? 1 : MIN_MINIMUM_S;
  const minimumSeconds = keep.minimumSeconds ?? DEFAULT_MINIMUM_S;
  if (!(typeof minimumSeconds === 'number' && Number.isFinite(minimumSeconds) && minimumSeconds >= floor && minimumSeconds <= MAX_MINIMUM_S)) {
    throw new TypeError(`nfx: keep.minimumSeconds must be ${floor} to ${MAX_MINIMUM_S}`);
  }
  return { store, minimumSeconds };
}

/** The current revision of the manifest at `a` across `relays` (`ws://` or `wss://` URLs). */
export function resolveManifest(a: string, relays: string[], options: ResolveOptions = {}): Promise<ResolvedManifest> {
  return resolveOverRelays(a, relays, options.timeoutMs);
}

/**
 * Report the origins, trackers and STUN servers seeders' live beacons for `a` name, and
 * which renditions they hold, each time that changes (the newest unexpired beacon per
 * seeder counts, at most 64 seeders, the creator's own beacon always; `https://` origins
 * only, at most 32, with the renditions beacons claim each serves, a hint for `open()`;
 * `wss://` trackers only, at most 4; `availability`). STUN servers come from beacons' `stun`
 * endpoints, global unicast addresses only: the creator's own beacon's (`stunCreator`, and
 * `stunServers`, what `selectStun` picks for a page with none of its own), and every seeder's
 * for the fallback (`stunSeeders`). STUN service announcements are not read. Origins come in
 * NFX-17 §4.2's tiers (`OriginSource.tier`): pass them to `open()` and `Session.addSources`.
 * Returns `stop`, which closes the subscriptions; `stop.delivered(url)` tells the watch an
 * origin delivered a file, so the first key that named it keeps its place. With `ask: true`,
 * `stop.ask()` asks the video's seeders to answer at once (NFX-17): call it when the viewer
 * presses Play. It publishes one event, from a throwaway key, that says which video is
 * starting; a page MUST offer a way to turn it off.
 */
export function watchEndpoints(
  a: string,
  namespace: string,
  relays: string[],
  onChange: (endpoints: Endpoints) => void,
  options: WatchOptions = {},
): EndpointWatch {
  return watchBeacons(a, namespace, relays, onChange, options);
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** `HTMLMediaElement.HAVE_FUTURE_DATA`: below it the element cannot play on from where it is. */
const HAVE_FUTURE_DATA = 3;
/** How long a session that picks its levels again waits for a peer it has not asked yet. */
const REPICK_PEER_WAIT_MS = 2000;
/** Playback with nothing to play for this long, with peers first, is `waiting`. */
const WAITING_AFTER_MS = 2000;

function abortError(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException('aborted', 'AbortError');
}

/**
 * Play a video in `el`. Resolves once a hash list has verified, the origin has answered
 * which allowed renditions it holds, and hls.js has started; levels follow (`levels`
 * event). Rejects if the manifest fails NFX-02, if no origin serves a hash list that
 * verifies and answers for an allowed rendition's init (`OpenCommon` has the rule), if
 * `renditions` names one the hash list lacks, if MediaSource is missing (native HLS would
 * play unverified bytes), or if `signal` aborts first. A rejected `open()` leaves nothing
 * running.
 */
export async function open(el: HTMLVideoElement, options: OpenOptions): Promise<Session> {
  const { signal } = options;
  // With a manifest and Nostr signaling a page needs no origin: it finds peers in the video
  // room and takes its start-up files from them (NFX-10 §§6.9-6.10).
  const fromPeers = typeof options.manifestJson === 'string' && (options.signaling as { kind?: unknown } | undefined)?.kind === 'nostr';
  const origins = checkOriginSources(options.origins, fromPeers);
  const wanted = checkRenditions(options.renditions);
  const signaling = checkSignalingOption(options.signaling);
  const iceServers = checkIceServers(options.iceServers ?? []);
  checkStunFallbackServers(signaling, iceServers);
  const autoplay = options.autoplay ?? true;
  const level = options.level;
  const httpWindow = options.httpWindow;
  if (level !== undefined && !(Number.isSafeInteger(level) && level >= 0)) throw new TypeError('nfx: level must be a whole number');
  if (httpWindow !== undefined && !(Number.isSafeInteger(httpWindow) && httpWindow >= 0 && httpWindow <= 600)) {
    throw new TypeError('nfx: httpWindow must be 0 to 600 seconds');
  }
  const given = checkSegmentSource(options, signaling !== null);
  // With no origin there is nothing to rescue with: every mode is peers-only (decision 0112
  // point 5), `https-first` included.
  const segmentSource: SegmentSource = origins.length === 0 ? 'peers-only' : given.segmentSource;
  const peerWaitMs = given.peerWaitMs;
  const keeping = checkKeep(options.keep);
  if (signal?.aborted) throw abortError(signal);
  await loadWasm();

  let root: string;
  let binding: ManifestBinding | undefined;
  let manifestA: string | undefined;
  if (typeof options.manifestJson === 'string') {
    // NFX-02 again, whoever fetched it: the anchor comes from a signature, never a caller.
    const m = JSON.parse(verifyManifest(options.manifestJson)) as { root: string; video: string; segs: number; a: string };
    root = m.root;
    binding = { video: m.video, segs: m.segs };
    manifestA = m.a;
  } else {
    root = String(options.root);
    const { video, segs } = options;
    binding = typeof video === 'string' && Number.isSafeInteger(segs) && (segs ?? 0) > 0 ? { video, segs: segs! } : undefined;
  }
  if (!Hls.isSupported()) throw new Error('MediaSource unavailable: this player only plays verified bytes');

  let dead = false;
  const emit = (e: PlayerEvent): void => {
    if (dead) return;
    try {
      options.onEvent?.(e);
    } catch (err) {
      globalThis.reportError?.(err);
    }
  };
  const log = (m: string): void => emit({ type: 'log', message: m });

  // Keeping (NFX-10 §7): the store is the first tier for every file, and learns what is played.
  const keep =
    keeping === null
      ? null
      : new KeepSession({
          keeper: keeping.store,
          root,
          minimumSeconds: keeping.minimumSeconds,
          sha256: sha256Hex,
          log,
          onState: (state, why) => emit({ type: 'keep', state, ...(why === undefined ? {} : { why }) }),
        });
  try {
    if (keep !== null) await keep.start();
    return await openWith(el, { root, binding, manifestA, origins, wanted, signaling, iceServers, autoplay, level, httpWindow, segmentSource, peerWaitMs, signal }, keep, emit, log, () => {
      dead = true;
    });
  } catch (e) {
    keep?.close();
    throw e;
  }
}

interface Checked {
  root: string;
  binding: ManifestBinding | undefined;
  /** The manifest's address, when `open()` was given the manifest: names its video room. */
  manifestA: string | undefined;
  origins: ReturnType<typeof checkOriginSources>;
  wanted: string[] | null;
  signaling: Signaling | null;
  iceServers: RTCIceServer[];
  autoplay: boolean;
  level: number | undefined;
  httpWindow: number | undefined;
  segmentSource: SegmentSource;
  peerWaitMs: number;
  signal: AbortSignal | undefined;
}

/** `open()` once its options are checked. */
async function openWith(
  el: HTMLVideoElement,
  c: Checked,
  keep: KeepSession | null,
  emit: (e: PlayerEvent) => void,
  log: (m: string) => void,
  silence: () => void,
): Promise<Session> {
  const { root, manifestA, origins, signaling, iceServers, peerWaitMs } = c;
  // Nostr signaling starts before the hash list: the file channel (NFX-10 §6.10) is a tier of
  // its own for every start-up file, the video room (§6.9) finds peers from the manifest
  // alone, and the stream rooms later share the session key and the relay sockets.
  const nostr = signaling?.kind === 'nostr' ? newSignaler(signaling, iceServers, log) : undefined;
  let files: FileChannelProvider | null = null;
  let videoRoom: RoomClient | null = null;
  // Where the session takes its files from now: `setSegmentSource` changes it while it plays.
  const policy = { source: c.segmentSource };
  // The file channel is a start-up tier when peers come first, or when there is no origin
  // (decision 0112 point 8); under `https-first` with origins, start-up files stay on HTTPS.
  if (nostr !== undefined && c.segmentSource !== 'https-first') {
    const f = new FileChannelProvider({
      root,
      firstPeerWaitMs: peerWaitMs,
      findsPeers: manifestA !== undefined,
      morePeers: () => videoRoom?.offerMore(),
      // A mismatch drops the peer for the session: every connection to it, in every room (§6.10).
      onMismatch: (peer) => nostr.dropPeer(peer),
      log,
    });
    files = f;
    nostr.onFileChannel = (peer, channel, room) => f.add(peer, channel, room);
    if (manifestA !== undefined) {
      videoRoom = nostr.videoRoom(manifestA, {
        rtcConfig: () => ({ iceServers }),
        wanting: () => f.wanting,
        connected: (peer) => f.has(peer),
      });
      videoRoom.start();
      log(`files: in the video room of ${manifestA}${origins.length === 0 ? '; no origin: every start-up file comes from peers' : ''}`);
    }
  }
  // With no origin, or under `peers-only` (which asks none), a browser whose WebRTC is blocked
  // can never start: `open()` rejects as soon as the WebRTC check says so (decision 0112 point 6)
  // instead of waiting for peers forever.
  const opening = new AbortController();
  const onAbort = (): void => opening.abort(c.signal?.reason);
  if (c.signal?.aborted) onAbort();
  c.signal?.addEventListener('abort', onAbort, { once: true });
  let settled = false;
  if (files !== null && c.segmentSource === 'peers-only') {
    const none = origins.length === 0 ? 'no origin' : 'peers only (segmentSource peers-only asks no origin)';
    void probeWebRtc(iceServers, undefined, undefined, opening.signal).then((probe) => {
      if (settled || probe.ok) return;
      log(`files: WebRTC check: ${probe.why}; with ${origins.length === 0 ? 'no origin' : 'peers only'} nothing can be played`);
      opening.abort(new Error(`nfx: ${none}, and this browser's WebRTC is blocked (${probe.why})`));
    });
  }
  // The session ends with the caller's signal too; once it has ended, the caller's signal holds
  // no listener of it.
  const ended = (): void => {
    silence();
    c.signal?.removeEventListener('abort', onAbort);
  };
  try {
    // The session keeps `opening.signal` as its own: the caller's abort still reaches it.
    const session = await openFrom(el, { ...c, signal: opening.signal }, keep, emit, log, ended, { nostr, files, videoRoom, policy });
    settled = true;
    return session;
  } catch (e) {
    settled = true;
    c.signal?.removeEventListener('abort', onAbort);
    // open() failed: nothing of the mesh is left running.
    files?.destroy();
    nostr?.destroy();
    throw e;
  }
}

/** What `openWith` starts before the hash list, and `start()` then owns. */
interface Early {
  nostr: NostrSignaler | undefined;
  files: FileChannelProvider | null;
  videoRoom: RoomClient | null;
  /** The session's source now (`setSegmentSource` changes it): whether HTTP may be asked. */
  policy: { source: SegmentSource };
}

/** The Nostr signaler of a session, with its STUN fallback and its relays' STUN servers. */
function newSignaler(signaling: Extract<Signaling, { kind: 'nostr' }>, iceServers: RTCIceServer[], log: (m: string) => void): NostrSignaler {
  const fallback = signaling.stunFallback ? new StunFallbackBook(signaling.stunFallback, iceServers.flatMap((i) => i.urls)) : null;
  // The relays' documents are read beside their sockets; nothing waits for them.
  const relayStun = signaling.relayStun ? new RelayStunBook(signaling.relayStun, signaling.relays, log) : null;
  return new NostrSignaler(signaling.relays, log, signaling.remoteCandidates ?? 'all', fallback, relayStun);
}

/** The base a session's anchor builds its URLs on when no origin delivered its files: never fetched. */
const PEER_ORIGIN = 'https://peers.invalid';

async function openFrom(
  el: HTMLVideoElement,
  c: Checked,
  keep: KeepSession | null,
  emit: (e: PlayerEvent) => void,
  log: (m: string) => void,
  silence: () => void,
  early: Early,
): Promise<Session> {
  const { root, binding, origins, wanted, signaling, iceServers, autoplay, level, httpWindow, segmentSource, peerWaitMs, signal } = c;
  // The file-channel tier (`files` below is the hash list's files).
  const { files: tier } = early;
  // A page that speaks the file channel asks no origin under `peers-only`, for no file (NFX-10
  // §7.3, decision 0112 point 5): its origins are kept for a later switch. One without the file
  // channel takes its start-up files over HTTPS whatever the source (§7.3 is for the former).
  const httpOn = (): boolean => tier === null || early.policy.source !== 'peers-only';
  const peersAlone = !httpOn();
  let anchor: Anchor | null = null;
  let renditions: string[] = [];
  // Levels picked again without the renditions set aside (§6.10), while peers alone deliver.
  let repick: ((aside: SetAside, every: boolean) => Promise<string[] | null>) | null = null;
  const failures: string[] = [];
  const skip = (origin: string, why: string): void => {
    failures.push(`${origin}: ${why}`);
    emit({ type: 'origin', origin, ok: false, why });
  };
  // Every source the session knows, in NFX-17 §4.2's tiers. The hash list comes from whichever
  // delivers a copy that verifies against `root` first (§4.3), whoever sent it.
  const sources = new SessionSources(
    root,
    origins.map((o) => ({ url: o.url, tier: o.tier, renditions: o.renditions })),
    { providers: [...(keep === null ? [] : [keep]), ...(tier === null ? [] : [tier])], http: httpOn, ...(tier === null ? {} : { meter: tier.meter }) },
  );
  sources.bind({ log, reject: (source, path) => skip(source, `${path} did not verify`) });
  const built: { list: Anchor | null } = { list: null };
  let delivered: string;
  try {
    const got = await sources.get(
      root,
      (bytes) => {
        try {
          built.list = Anchor.fromBytes('', root, bytes, binding);
          return true;
        } catch {
          return false;
        }
      },
      signal,
      true,
      MAX_HASH_LIST_BYTES,
    );
    delivered = got.source;
  } catch (e) {
    if (signal?.aborted) throw abortError(signal);
    // Peers only, and no video room to meet them in before the hash list: nothing could serve it.
    const why = peersAlone && c.manifestA === undefined ? '; peers-only asks no origin, and a bare root names no video room to find peers in: pass manifestJson' : '';
    throw new Error(`no ${peersAlone ? 'peer' : 'origin'} served a hash list that verifies (${message(e)}${failures.length > 0 ? `; ${failures.join('; ')}` : ''}${why})`);
  }
  const list = built.list;
  if (list === null) throw new Error('no origin served a hash list that verifies');
  sources.learnSizes(list.fileSizes());
  const files = list.files();
  sources.learnFiles(files, list.master);
  keep?.learnList({
    video: list.video,
    files,
    renditions: list.renditions.map((r) => ({ id: r.id, playlist: r.playlist, swarm: list.streamSwarmId(`/${root}/${r.playlist}.m3u8`) ?? null })),
  });
  const listed = (playlist: string, bytes: Uint8Array): boolean => verifies(list, `/${root}/${playlist}.m3u8`)(bytes);
  const here = keep === null ? new Map<string, { text: string; init: string | null }>() : await keep.startFiles(list.renditions, listed, signal);
  if (signal?.aborted) throw abortError(signal);
  // A hash list from the keep store names no origin that delivered it.
  const fromHttp = sources.isProvider(delivered) ? null : delivered;
  if (delivered === tier?.name) log('hash list verified, from a peer over the file channel');
  tier?.learnHashList(
    list.renditions.map((r) => r.id),
    new Map(list.renditions.map((r) => [r.playlist, r.id])),
  );

  if (tier !== null) {
    const stop = signal ?? new AbortController().signal;
    repick = async (aside, every) => {
      const here = anchor;
      if (here === null) return null;
      await tier.lookForPeers(REPICK_PEER_WAIT_MS, stop);
      return peerLevels(here, tier, sources, keep, wanted, false, log, signal, aside, every);
    };
  }
  // Peers first (NFX-10 §6.10 "Which levels"): the renditions their `have` names, each once
  // its playlist and init have verified. The origins' only when no peer confirms one in the
  // 8 s; with peers alone (no origin, or `peers-only`) never: the page waits for peers.
  if (tier !== null && (peersAlone || (await tier.firstPeer(signal ?? new AbortController().signal)))) {
    if (signal?.aborted) throw abortError(signal);
    const loaded = list.at(origins[0]?.url ?? PEER_ORIGIN);
    const picked = await peerLevels(loaded, tier, sources, keep, wanted, peersAlone, log, signal);
    if (picked !== null) {
      anchor = loaded;
      renditions = picked;
    }
  }

  // Which renditions the session offers is what a source answers for (nfx #85), asked of the
  // source that delivered the hash list first, then the rest. What beacons say an origin
  // serves (`hint`) only orders them.
  // In tier order, the deliverer first, and at most 3 open hosts asked (NFX-17 §4.2).
  const tierOf = (o: { url: string; tier: number }): number => (o.url === fromHttp ? 0 : o.tier === 4 ? 3.5 : o.tier);
  const ranked = originOrder(origins, wanted).sort((x, y) => tierOf(x) - tierOf(y));
  const order = capOpenHosts(
    ranked.filter((o) => !sources.rejects(o.url)),
    fromHttp,
  );
  // Never under `peers-only`: the probe would ask the origins.
  for (const { url: origin, renditions: hint } of anchor === null && !peersAlone ? order : []) {
    const loaded = list.at(origin);
    let picked: Selection;
    // A rendition whose playlist and init the keep store holds is held here, whatever the origin answers.
    const local = new Set<string>();
    const probe = initProbe(loaded, keep, here, local);
    try {
      // A RangeError (an id the hash list lacks) ends open(), before any probe: every
      // origin serves the same list.
      picked = await selectRenditions(
        loaded.renditions.map((r) => r.id),
        wanted,
        hint,
        probe,
        { signal },
      );
    } catch (e) {
      if (signal?.aborted) throw abortError(signal);
      throw e;
    }
    renditions = picked.renditions;
    const summary = describeProbes(picked.outcomes) + (picked.unasked > 0 ? `; ${picked.unasked} more not asked for (at most ${MAX_RENDITIONS})` : '');
    if (renditions.length === 0) {
      skip(origin, `it holds none of the allowed renditions (${summary})`);
      continue;
    }
    const kept = renditions.filter((id) => local.has(id));
    if (kept.length > 0) log(`kept here: ${kept.join(', ')} (playlist and init in the keep store)`);
    log(`${origin} holds ${renditions.filter((id) => !local.has(id)).join(', ') || 'none'} of the allowed renditions (${summary})`);
    anchor = loaded;
    // An origin that answered for none of them has served nothing yet.
    if (kept.length < renditions.length) emit({ type: 'origin', origin, ok: true });
    break;
  }
  if (anchor === null) throw new Error(`no origin served a hash list that verifies and held an allowed rendition (${failures.join('; ')})`);
  if (signal?.aborted) throw abortError(signal);
  log(`hash list verified: ${anchor.size} files of ${anchor.video}${binding ? ' (bound to the manifest)' : ''}`);
  const levelRule = { renditions, preferStart: wanted !== null };
  return start(el, anchor, { signaling, iceServers, autoplay, level, httpWindow, segmentSource, peerWaitMs, signal, ...levelRule, repick, sources, keep, hasOrigin: origins.length > 0, ...early }, emit, log, silence);
}

/**
 * The renditions peers hold (NFX-10 §6.10 "Which levels", steps 3 and 4): of the allowed ones,
 * those their `have` names in `whole` and then those it names only in `part` are probed, each
 * by its media playlist and init fetched through the session's tiers and verified, 6 at a time
 * and 8 s in all; of the verified ones, those a `have` names in `whole` once the probes are
 * done are offered, or those one then names in `part` when none is (a `have` withdrawn meanwhile,
 * by a `missing`, or by its peer leaving, names nothing). A rendition is verified only when both
 * files' bytes came from a peer (or the keep store, §7.3): HTTPS may rescue them for the session,
 * but confirms nothing here, so a file whose first copy came over HTTPS is asked of a peer too
 * (`FileChannelProvider.confirm`: once per file, the copy over HTTPS kept for playback). Null
 * when none is confirmed, unless `forever` (peers alone: no origin, or `peers-only`), when it
 * waits for more peers and asks again until one is and the master playlist has verified too
 * (./peer-start.ts), or `signal` aborts.
 */
async function peerLevels(
  loaded: Anchor,
  files: FileChannelProvider,
  sources: SessionSources,
  keep: KeepSession | null,
  wanted: string[] | null,
  forever: boolean,
  log: (m: string) => void,
  signal: AbortSignal | undefined,
  aside: SetAside | null = null,
  every = false,
): Promise<string[] | null> {
  const ids = loaded.renditions.map((r) => r.id);
  const left = (list: string[]): string[] => (aside === null ? list : aside.left(list));
  const base = `${loaded.origin}/${loaded.root}/`;
  const stop = signal ?? new AbortController().signal;
  const check = (): void => {
    if (signal?.aborted) throw abortError(signal);
  };
  const pick = async (): Promise<string[] | null> => {
    await files.haveFromAll(1_000, stop);
    check();
    const named = files.levels(left(sessionRenditions(ids, wanted, null)));
    const either = [...named.whole, ...named.part];
    if (either.length > 0) {
      const probe: Probe = async (id, probeSignal) => {
        if (!either.includes(id)) throw new Error('no peer names it');
        const r = loaded.renditions.find((x) => x.id === id)!;
        const playlistUrl = `${base}${r.playlist}.m3u8`;
        const playlistPath = pathUnder(loaded, playlistUrl);
        const got = await sources.get(playlistPath, verifies(loaded, playlistUrl), probeSignal, true);
        const text = new TextDecoder('utf-8', { fatal: true }).decode(got.bytes);
        sources.learnPlaylist(text, id);
        keep?.learnPlaylist(text, id);
        const init = initUrl(text, playlistUrl);
        if (init === null || !init.startsWith(base) || !CONTENT_NAME.test(init.slice(base.length))) throw new Error('its playlist names no init');
        const initPath = pathUnder(loaded, init);
        await sources.get(initPath, verifies(loaded, init), probeSignal, true);
        // HTTPS may rescue either file, but only bytes that came from a peer confirm that peers
        // hold the rendition (§6.10 "Which levels": verified "from any peer"), or from the keep
        // store, whose renditions may be offered as an origin's are (§7.3). A file whose first
        // copy came over HTTPS is asked of a peer as well (that copy still plays): a peer's
        // transfer of it confirms, the copy alone never does. Without that the rendition is not
        // the peers'; when none is, the origins' answers choose (above).
        const byPeer = async (path: string, url: string): Promise<boolean> => {
          if (sources.fromProvider(path)) return true;
          const want = sources.want(path, undefined);
          return want !== null && (await files.confirm(want, verifies(loaded, url), probeSignal));
        };
        if (!(await byPeer(playlistPath, playlistUrl)) || !(await byPeer(initPath, init))) throw new Error('its playlist or init came over HTTPS, and no peer has sent it');
        return 200;
      };
      // Two queues side by side in the one 8 s window, half the probes each (all of them for
      // one when the other is empty), so whole renditions that stall never keep the part ones
      // from being probed (§6.10 "Which levels").
      const share = (other: readonly string[]): number => (other.length > 0 ? Math.ceil(PROBE_CONCURRENCY / 2) : PROBE_CONCURRENCY);
      let outcomes: Map<string, ProbeOutcome>;
      try {
        const [w, p] = await Promise.all([
          named.whole.length > 0 ? probeAll(named.whole, probe, { concurrency: share(named.part), signal }) : new Map<string, ProbeOutcome>(),
          named.part.length > 0 ? probeAll(named.part, probe, { concurrency: share(named.whole), signal }) : new Map<string, ProbeOutcome>(),
        ]);
        outcomes = new Map([...w, ...p]);
      } catch (e) {
        if (signal?.aborted) throw abortError(signal);
        throw e;
      }
      const verified = sessionRenditions(ids, wanted, [...outcomes].filter(([, o]) => o.held).map(([id]) => id));
      const summary = describeProbes(outcomes);
      // The claims as they stand now, not as they stood before the probes: a `have` answered by
      // `missing` for its rendition's playlist or init is ignored from then on, and one whose peer
      // left counts no more (§6.10 "Which levels"), so a rendition it alone named is not offered.
      // After the restore every verified one a `have` names is offered, whole or in part.
      const { chosen, inPart } = peerChoice(verified, files.levels(left(sessionRenditions(ids, wanted, null))), every);
      if (chosen.length > 0) {
        log(`peers hold ${chosen.join(', ')} of the allowed renditions${inPart ? ', in part' : ''} (${summary})`);
        return chosen;
      }
      log(`no peer confirmed an allowed rendition (${summary})`);
    }
    return null;
  };
  // With peers alone, step 3 ends only once the master playlist has verified too (§6.10
  // "Starting from a manifest"): hls.js loads it first, and no origin could rescue it. The file
  // channel asks for it beside the probes, again on each new peer and every 10 s, until it comes.
  const masterUrl = `${base}master.m3u8`;
  const master = async (): Promise<boolean> => {
    try {
      await sources.get(pathUnder(loaded, masterUrl), verifies(loaded, masterUrl), signal, true);
      return true;
    } catch {
      check();
      return false;
    }
  };
  // Still wanting files: offer to more of the video room, and probe again when a new peer is
  // ready or 10 s have passed (or `wake` aborts: the master playlist came).
  const more = async (wake: AbortSignal): Promise<void> => {
    log(`files: waiting for a peer that holds an allowed rendition and the master playlist (${files.ready} with a file channel)`);
    const either = new AbortController();
    const end = (): void => either.abort();
    stop.addEventListener('abort', end, { once: true });
    wake.addEventListener('abort', end, { once: true });
    if (stop.aborted || wake.aborted) end();
    try {
      await files.lookForPeers(NEW_PEER_WAIT_MS, either.signal);
    } finally {
      stop.removeEventListener('abort', end);
      wake.removeEventListener('abort', end);
    }
  };
  return untilStartable({ pick, master, more, forever, check, log });
}

/**
 * How to ask the origin `anchor` came from whether it holds a rendition (./probe.ts): its
 * media playlist, fetched and verified against the hash list, names its init (NFX-05 §3),
 * and a GET of that init must answer 200 or 206. Every URL is one the hash list names,
 * under `<origin>/<root>/`: the playlist's content name, and the init's, read from bytes
 * that verified.
 *
 * `here` is what the keep store holds of the two (`KeepSession.startFiles`), the rest comes
 * from the origin: a rendition both come from the store for is held here (added to `local`,
 * NFX-10 §7.3); one the origin served either for is the origin's answer.
 */
/** `<sha256>.<ext>`: a content name (NFX-05 §3), with no path, query or fragment. */
const CONTENT_NAME = /^[0-9a-f]{64}\.[0-9A-Za-z]{1,8}$/;

function initProbe(anchor: Anchor, keep: KeepSession | null, here: ReadonlyMap<string, { text: string; init: string | null }>, local: Set<string>): Probe {
  const base = `${anchor.origin}/${anchor.root}/`;
  return async (id, signal) => {
    const r = anchor.renditions.find((x) => x.id === id);
    if (r === undefined) throw new Error('not a rendition of the hash list');
    const playlistUrl = `${base}${r.playlist}.m3u8`;
    const kept = here.get(id);
    let text = kept?.text;
    if (text === undefined) {
      try {
        const bytes = await anchor.fetchChecked(playlistUrl, Math.min(r.playlistSize ?? MAX_HASH_LIST_BYTES, MAX_HASH_LIST_BYTES), signal);
        text = new TextDecoder('utf-8', { fatal: true }).decode(bytes);
      } catch (e) {
        throw new Error(`playlist: ${message(e)}`);
      }
    }
    keep?.learnPlaylist(text, id);
    // A content name right under `<origin>/<root>/` (NFX-05 §3), and one the hash list names:
    // nothing else is ever requested, whatever the playlist holds.
    const init = initUrl(text, playlistUrl);
    if (init === null || !init.startsWith(base) || !CONTENT_NAME.test(init.slice(base.length))) throw new Error('its playlist names no init');
    anchor.expected(init); // throws for a file the hash list does not name
    if (kept !== undefined && kept.init !== null && kept.init === contentHash(init)) {
      local.add(id);
      return 200;
    }
    return probeStatus((url, req) => fetch(url, req), init, signal);
  };
}

interface StartOptions {
  /** The session's renditions, in order of preference (`OpenCommon` has the rule). */
  renditions: string[];
  /** Whether `open()` had an origin: without one the session stays peers-only until one is added. */
  hasOrigin: boolean;
  /** Start on the first of `renditions` (the caller named them), unless `level` pins one. */
  preferStart: boolean;
  /**
   * Picks the levels again without those set aside (§6.10), or null: no file channel to ask.
   * With `every` (after the restore), every allowed rendition a peer names, whole or in part.
   */
  repick: ((aside: SetAside, every: boolean) => Promise<string[] | null>) | null;
  signaling: Signaling | null;
  iceServers: RTCIceServer[];
  autoplay: boolean;
  level: number | undefined;
  httpWindow: number | undefined;
  segmentSource: SegmentSource;
  peerWaitMs: number;
  signal: AbortSignal | undefined;
  /** Where every file comes from (NFX-17 §§4.2-4.3). */
  sources: SessionSources;
  /** What the session keeps (NFX-10 §7), or null. */
  keep: KeepSession | null;
  /** The Nostr signaler `openWith` started, if signaling is Nostr. */
  nostr: NostrSignaler | undefined;
  /** The file channel's tier (NFX-10 §6.10), with Nostr signaling. */
  files: FileChannelProvider | null;
  /** The video room (§6.9), when `open()` was given the manifest. */
  videoRoom: RoomClient | null;
  /** The session's source now, which its start-up files follow too (`openWith`'s). */
  policy: { source: SegmentSource };
}

function start(
  el: HTMLVideoElement,
  anchor: Anchor,
  o: StartOptions,
  emit: (e: PlayerEvent) => void,
  log: (m: string) => void,
  silence: () => void,
): Session {
  let dead = false;
  let verified = 0;
  let originBytes = 0;
  let playing = false;
  let levels: Level[] = [];
  const rejected: Rejection[] = [];
  const reject = (r: Rejection): void => {
    if (rejected.length < 1000) rejected.push(r);
    emit({ type: 'rejected', ...r });
    log(`REJECTED ${r.url}: ${r.why}`);
  };
  // The playlists of the session's renditions: the master playlist is cut to their variants,
  // so hls.js (and the mesh, which reads hls.js's levels) never learns of another.
  let renditions = o.renditions;
  let allowed = new Set<string>();
  let keep = new Set<string>();
  const offer = (ids: string[]): void => {
    renditions = ids;
    allowed = new Set(ids);
    keep = new Set(anchor.renditions.filter((r) => allowed.has(r.id)).map((r) => r.playlist));
  };
  offer(o.renditions);
  const cut = (url: string, text: string): string => {
    try {
      const c = cutMaster(text, url, keep);
      if (c.kept === 0) throw new Error('the master playlist lists none of the allowed renditions');
      log(`master playlist cut to ${c.kept} variant(s), for ${renditions.join(', ')}`);
      return c.text;
    } catch (e) {
      log(`master playlist refused: ${message(e)}`);
      throw e;
    }
  };
  o.sources.bind({
    buffer: () => bufferedAhead(el),
    // Each source that delivers a file (a page passes it on to `EndpointWatch.delivered`).
    delivered: (origin) => emit({ type: 'origin', origin, ok: true }),
    reject: (source, path) => {
      let sha256: string | null = null;
      try {
        sha256 = anchor.expected(`${anchor.origin}/${path}`);
      } catch {
        // a path the hash list does not name is reported with sha256 null
      }
      reject({ sha256, url: `${source}/${path}`, why: 'bytes that do not verify; source stopped for the session' });
    },
  });
  // Every file comes through the session's sources, which retry, hedge and change source
  // themselves (NFX-17 §4.3): hls.js retries nothing, and never times a load out first.
  const noRetry = { default: { maxTimeToFirstByteMs: Infinity, maxLoadTimeMs: 3_600_000, timeoutRetry: null, errorRetry: null } };
  const base = {
    loader: sourcedLoader(
      anchor,
      o.sources,
      (sha256, url, bytes, source) => {
        verified += 1;
        // Bytes the keep store served came from no origin.
        if (!o.sources.isProvider(source)) originBytes += bytes;
        emit({ type: 'verified', sha256, url });
      },
      cut,
      (text, rendition) => o.keep?.learnPlaylist(text, rendition),
    ),
    progressive: false,
    fragLoadPolicy: noRetry,
    playlistLoadPolicy: noRetry,
    manifestLoadPolicy: noRetry,
  };
  let hls: Hls;
  let hasOrigin = o.hasOrigin;
  let mesh: MeshStats | null = null;
  // Ends the WebRTC check with the session, so it leaves no connection behind.
  const probing = new AbortController();
  /** Changes where the mesh takes segments from, while it plays; set once there is a mesh. */
  let applySource: ((source: SegmentSource) => void) | null = null;
  // How many times the source has changed: a wait outside `peers-only` in between, however short,
  // ends the one a re-pick was asked for (`sameWait`).
  let sourceChanges = 0;
  const book = new PeerBook();
  // What peers sent of each segment: the set-aside wait counts the one playback needs (§6.10).
  const segmentBytes = new SegmentBytes();
  const nostr = o.nostr;
  let engine: string;
  if (o.signaling !== null) {
    const signaling = o.signaling;
    mesh = {
      signaling: signaling.kind,
      trackers: [],
      relays: [],
      swarms: [],
      bytes: { http: 0, p2p: 0 },
      uploaded: 0,
      peers: 0,
      rejected: [],
      connected: 0,
      segments: { http: 0, p2p: 0 },
      peerList: [],
      signal: null,
      source: o.segmentSource,
      rescues: 0,
      waiting: false,
      webrtc: 'unknown',
      startup: { peerMs: null, peerSegmentMs: null, segmentMs: null },
    };
    const HlsWithP2P = HlsJsP2PEngine.injectMixin(Hls);
    const tuning: MeshTuning = {
      ...(o.httpWindow === undefined ? {} : { httpWindow: o.httpWindow }),
      segmentSource: o.segmentSource,
      peerWaitMs: o.peerWaitMs,
      segmentBytes,
      onRescue: (url) => {
        emit({ type: 'rescue', url });
        log(`mesh: rescue over HTTPS: ${url}`);
      },
    };
    const p2p = meshConfig(anchor, signaling, o.iceServers, mesh, log, tuning, nostr, book);
    // The engine's HTTP downloads go through the session's sources too, and a segment is
    // assembled from one source's (or one peer's) bytes only (NFX-17 §4.3; engine patch).
    Object.assign(p2p.p2p.core, {
      httpSegmentFetch: async (url: string, signal: AbortSignal | undefined): Promise<Uint8Array> =>
        (await o.sources.get(pathUnder(anchor, url), verifies(anchor, url), signal)).bytes,
      segmentFromOneSource: true,
    });
    // Keeping: the engine's segments live in the session's storage, the keep store behind it.
    const keep = o.keep;
    if (keep !== null) {
      keep.meshOn = true;
      Object.assign(p2p.p2p.core, { customSegmentStorageFactory: () => keep.segmentStorage() });
    }
    hls = new HlsWithP2P({ ...base, ...p2p } as never);
    engine = `hls.js ${Hls.version} + ${P2P_ENGINE}`;
    const filtered = nostr?.remoteCandidates === 'global' ? ' (remote candidates: global unicast UDP only)' : '';
    const atRelays = nostr?.relayStun ? ' (STUN at its relays too)' : '';
    log(`mesh: ${signaling.kind} ${(signaling.kind === 'nostr' ? signaling.relays : signaling.urls).join(' ')}${filtered}${atRelays}`);
    if (o.segmentSource !== 'https-first') log(`mesh: segments from ${o.segmentSource} (peers get ${o.peerWaitMs} ms)`);
    // Can this browser's WebRTC reach anyone? If not, say so once, and stop waiting for peers.
    const meshStats = mesh;
    const p2pEngine = (hls as unknown as { p2pEngine?: { applyDynamicConfig?: (c: unknown) => void } }).p2pEngine;
    // The engine's settings for `source`. With WebRTC found blocked no peer will come, so
    // nothing waits for one.
    const configure = (source: SegmentSource): void => {
      const peerWaitMs = meshStats.webrtc === 'blocked' ? 0 : o.peerWaitMs;
      try {
        p2pEngine?.applyDynamicConfig?.({ core: segmentWindows(source, { httpWindow: o.httpWindow, peerWaitMs }) });
      } catch (e) {
        log(`mesh: could not change the engine's settings: ${message(e)}`);
      }
    };
    applySource = (source) => {
      configure(source);
      meshStats.source = source;
      sourceChanges += 1;
      // Start-up files follow it too, with the file channel (NFX-10 §7.3): no HTTPS under
      // `peers-only`, and with HTTPS back, the files waited for under it may be rescued now.
      o.policy.source = source;
      o.sources.recheck();
      log(`mesh: segments from ${source} from now on`);
    };
    void probeWebRtc(o.iceServers, undefined, undefined, probing.signal).then((probe) => {
      if (dead) return;
      meshStats.webrtc = probe.ok ? 'ok' : 'blocked';
      log(`mesh: WebRTC check: ${probe.why}`);
      if (probe.ok) return;
      emit({ type: 'mesh', state: 'blocked', why: probe.why });
      if (meshStats.source !== 'https-first') configure(meshStats.source);
    });
  } else {
    hls = new Hls(base);
    engine = `hls.js ${Hls.version}`;
  }

  const onPlaying = (): void => {
    if (dead) return;
    playing = true;
    emit({ type: 'playing' });
  };
  el.addEventListener('playing', onPlaying);
  // Peers first: say when playback has nothing to play because no peer has delivered the
  // next segment (`waiting`), and when it goes on (`resumed`). The element is the judge: it
  // lacks data to play on, and playing is what was last asked of it (`PlayIntent`: `autoplay`,
  // then its last play or pause). An element left paused, or paused before its first frame,
  // waits for no one.
  const intent = new PlayIntent(o.autoplay);
  // A reload for other levels plays on unless the viewer paused meanwhile (`ReloadResume`).
  const resume = new ReloadResume();
  const onPlay = (): void => {
    intent.played();
    resume.played();
  };
  const onPause = (): void => {
    intent.paused();
    resume.paused();
  };
  el.addEventListener('play', onPlay);
  el.addEventListener('pause', onPause);
  let waitTimer: ReturnType<typeof setInterval> | undefined;
  let plays = 0;
  const aside = new SetAside();
  let repicking = false;
  // The rendition a reload after a wait starts on (`SetAside.next`), read once by MANIFEST_PARSED.
  let moveTo: string | null = null;
  /** The URL of the segment playback needs next: where the buffer the playhead is in ends, in the level loading. */
  const neededSegment = (): string => {
    const frags = hls.levels[hls.loadLevel]?.details?.fragments;
    if (frags === undefined) return '';
    let t = el.currentTime;
    for (let i = 0; i < el.buffered.length; i++) {
      if (el.buffered.start(i) <= t + 0.1 && t <= el.buffered.end(i)) t = el.buffered.end(i);
    }
    return frags.find((f) => f.start <= t + 0.05 && t + 0.05 < f.start + f.duration)?.url ?? '';
  };
  /** Offers `next` and plays on from here, on `start` if one is named (ABR stays on). */
  const reload = (next: string[], start: string | null): void => {
    offer(next);
    levels = [];
    // Playing as it begins (the swap below pauses the element, silently): it plays on after,
    // unless the viewer pauses it meanwhile.
    resume.begin(intent.wanted && !el.paused);
    moveTo = start;
    plays += 1;
    hls.config.startPosition = el.currentTime;
    hls.loadSource(`${anchor.origin}/${anchor.root}/master.m3u8`);
  };
  const sameLevels = (next: string[]): boolean => next.length === renditions.length && next.every((r) => allowed.has(r));
  /**
   * The wait for the rendition playback needs has lasted (NFX-10 §6.10 "Which levels"). Until
   * the restore: pick the levels again without it, and play on from here; when no other
   * verifies, offer them all again. From then on: offer every allowed rendition a peer names,
   * whole or in part, and move playback to the one waited for least recently. A level the
   * viewer pinned is waited for. `stillStarved` says whether the wait that asked is still the
   * one (checked after each pick, before anything is kept of it).
   */
  const setAside = async (stillStarved: () => boolean): Promise<void> => {
    const id = levels[hls.loadLevel]?.id;
    if (o.repick === null || id === undefined || !hls.autoLevelEnabled) return;
    if (!aside.restored) {
      if (!aside.add(id)) return;
      log(`mesh: no peer gives segments of ${id}: looking for another rendition`);
      const next = await o.repick(aside, false);
      if (dead) return;
      if (!stillStarved() || !hls.autoLevelEnabled) {
        aside.undo(id);
        return;
      }
      if (next !== null) {
        if (!sameLevels(next)) reload(next, null);
        return;
      }
      aside.takeBack();
      log('mesh: no other rendition verifies: offering every one peers name, and moving on at each wait');
    }
    const next = await o.repick(aside, true);
    if (dead) return;
    // Nothing is recorded for a wait that ended meanwhile (it starts again by itself): the
    // rotation counts only the waits that moved, or would have moved, playback.
    if (!stillStarved() || !hls.autoLevelEnabled) return;
    const to = aside.next(id, next ?? [], performance.now());
    if (next === null || to === undefined) return;
    if (to === id && sameLevels(next)) return;
    log(`mesh: no peer gives segments of ${id}: playing ${to}, waited for least recently`);
    reload(next, to);
  };
  if (mesh !== null) {
    const meshStats = mesh;
    let starvedSince: number | null = null;
    let seenChanges = sourceChanges;
    /** The wait as it stands now, with the bytes peers have sent of `need`. */
    const mark = (need: string): WaitMark => ({
      since: starvedSince,
      changes: sourceChanges,
      peersOnly: meshStats.source === 'peers-only',
      segment: neededSegment(),
      bytes: segmentBytes.of(need),
    });
    waitTimer = setInterval(() => {
      if (dead) return;
      // With HTTPS first the origin delivers what peers do not: there is no wait to report.
      const starved = meshStats.source !== 'https-first' && el.readyState < HAVE_FUTURE_DATA && !el.ended && intent.wanted;
      starvedSince = starved ? (starvedSince ?? performance.now()) : null;
      // Standing still on one segment (§6.10 "Which levels"); after the restore, a byte of it
      // starts the wait again, as moving playback would restart a segment still coming. Only a
      // wait under `peers-only` counts: every other sample starts it again, and so does a change
      // of source since the last sample (one changed back between two samples included).
      const peersOnly = meshStats.source === 'peers-only';
      const changed = seenChanges !== sourceChanges;
      seenChanges = sourceChanges;
      const need = starved ? neededSegment() : '';
      const stuck = aside.stuck(starved && peersOnly && !changed, need, segmentBytes.of(need), performance.now());
      if (stuck && peersOnly && !repicking) {
        repicking = true;
        // The wait that asked for it must still be the one (`sameWait`): the same stall, under
        // `peers-only` throughout, on the same segment, and after the restore with no byte of it
        // since (a move would restart it).
        const then = mark(need);
        const stillWaiting = (): boolean => sameWait(then, mark(need), aside.restored);
        setAside(stillWaiting)
          .catch((e: unknown) => log(`mesh: could not pick the levels again: ${message(e)}`))
          .finally(() => {
            repicking = false;
          });
      }
      const waiting = starvedSince !== null && performance.now() - starvedSince >= WAITING_AFTER_MS;
      if (waiting === meshStats.waiting) return;
      meshStats.waiting = waiting;
      if (!waiting) {
        emit({ type: 'resumed' });
        return;
      }
      const peers = book.connected();
      emit({ type: 'waiting', reason: peers === 0 ? 'no-peer' : 'slow', peers });
      log(`mesh: waiting for ${peers === 0 ? 'a peer' : `${peers} connected peer(s) to deliver`}`);
    }, 500);
  }
  o.keep?.attach(el);
  hls.on(Hls.Events.MANIFEST_PARSED, (_, d) => {
    if (dead) return;
    const ids = d.levels.map((l) => anchor.renditionOf(l.url[0] ?? ''));
    if (ids.some((id) => id === null || !allowed.has(id))) {
      // Cannot happen after the cut; checked, not assumed. hls.js starts loading only after
      // this event, so the session ends before it fetches a segment.
      emit({ type: 'error', message: 'nfx: hls.js lists a level outside the allowed renditions' });
      log('fatal: a level outside the allowed renditions');
      queueMicrotask(destroy);
      return;
    }
    levels = d.levels.map((l, index) => ({ index, id: ids[index] ?? '', width: l.width, height: l.height, bitrate: l.bitrate }));
    // Levels picked again: the new MediaSource paused the element. It plays on if it was playing
    // as the reload began and the viewer has not paused it since (`ReloadResume`).
    const reloaded = resume.pending;
    const playOn = resume.end();
    // Only with the level choice on auto are levels picked again, so it stays on auto.
    const start = moveTo === null ? -1 : ids.indexOf(moveTo);
    moveTo = null;
    if (!reloaded && o.level !== undefined && o.level < d.levels.length) hls.currentLevel = o.level;
    // Moved on after a wait (§6.10): start on the rendition picked, ABR still on.
    else if (reloaded && start >= 0) hls.startLevel = start;
    else if (o.preferStart) {
      // The first of the caller's renditions that hls.js kept; ABR stays on (startLevel, not currentLevel).
      const first = renditions.map((id) => ids.indexOf(id)).find((i) => i >= 0);
      if (first !== undefined) hls.startLevel = first;
    }
    emit({ type: 'levels', levels: levels.map((l) => ({ ...l })) });
    log(`levels: ${levels.map((l) => `${l.id} (${l.height}p)`).join(' ')}`);
    // `autoplay` is for the first manifest; after a reload, only what the viewer wants now.
    if (reloaded ? playOn : o.autoplay) {
      plays += 1;
      const mine = plays;
      el.play().catch((e: unknown) => {
        // A reload for other levels ends the play it replaces (`AbortError`), and asks again.
        if (mine !== plays) return;
        intent.refused();
        emit({ type: 'error', message: `play: ${String(e)}` });
      });
    }
  });
  hls.on(Hls.Events.ERROR, (_, d) => {
    if (dead || !d.fatal) return;
    emit({ type: 'error', message: `${d.type}:${d.details}` });
    log(`fatal: ${d.details}`);
  });

  const destroy = (): void => {
    if (dead) return;
    dead = true;
    silence();
    o.signal?.removeEventListener('abort', destroy);
    el.removeEventListener('playing', onPlaying);
    el.removeEventListener('play', onPlay);
    el.removeEventListener('pause', onPause);
    if (waitTimer !== undefined) clearInterval(waitTimer);
    probing.abort();
    // hls.js stops its loaders and its worker, detaches the media (revoking the
    // MediaSource URL), and fires DESTROYING, on which the p2p engine destroys its core:
    // stream loaders, peers and the tracker sockets (or the Nostr rooms, which send their
    // disconnects). Then the Nostr signaler closes its relay sockets.
    hls.destroy();
    o.files?.destroy();
    nostr?.destroy();
    book.release();
    // Nothing kept is deleted; writes already queued finish.
    o.keep?.close();
    if (el.src.startsWith('blob:')) {
      el.removeAttribute('src');
      el.load();
    }
  };
  o.signal?.addEventListener('abort', destroy, { once: true });

  hls.loadSource(`${anchor.origin}/${anchor.root}/master.m3u8`);
  hls.attachMedia(el);

  return {
    get levels(): Level[] {
      return levels.map((l) => ({ ...l }));
    },
    setLevel(index: number): void {
      if (dead) return;
      if (!Number.isSafeInteger(index) || index < -1 || index >= levels.length) {
        throw new RangeError(`nfx: no level ${index}`);
      }
      hls.currentLevel = index;
    },
    stats(): Stats {
      return {
        engine,
        origin: anchor.origin === PEER_ORIGIN ? null : anchor.origin,
        root: anchor.root,
        video: anchor.video,
        verified,
        rejected: rejected.map((r) => ({ ...r })),
        levels: levels.map((l) => ({ ...l })),
        level: dead ? -1 : hls.currentLevel,
        playing,
        mesh:
          mesh === null
            ? null
            : {
                ...structuredClone(mesh),
                connected: dead ? 0 : book.connected(),
                peerList: book.list(),
                signal:
                  nostr === undefined
                    ? null
                    : { open: dead ? 0 : nostr.pool.openCount, ...nostr.stats },
                files: o.files === null ? null : o.files.snapshot(!dead && o.videoRoom !== null),
              },
        originBytes,
        bandwidthEstimate: dead ? 0 : hls.bandwidthEstimate,
        keep: o.keep?.stats() ?? null,
      };
    },
    addSources(list: readonly (string | OriginSource)[]): void {
      // An empty list is no change (every beacon may have expired); `open()` alone needs an origin.
      if (dead || list.length === 0) return;
      o.sources.add(checkOriginSources(list).map((x) => ({ url: x.url, tier: x.tier, renditions: x.renditions })));
      hasOrigin = true;
    },
    setSegmentSource(source: SegmentSource): void {
      const next = checkSegmentSource({ segmentSource: source }, mesh !== null).segmentSource;
      // With no origin there is nothing to rescue with: peers only until one is added.
      if (dead || mesh === null || applySource === null || next === mesh.source || (!hasOrigin && next !== 'peers-only')) return;
      applySource(next);
    },
    async addresses(): Promise<PeerAddress[]> {
      if (dead || mesh === null) return [];
      const found = await book.addresses();
      return dead ? [] : found;
    },
    destroy,
  };
}

/** `url`'s path under the session's anchor origin: `<root>` or `<root>/<name>`. */
function pathUnder(anchor: Anchor, url: string): string {
  const base = `${anchor.origin}/`;
  if (!url.startsWith(base)) throw new Error(`nfx: ${url} is not under the session's origin`);
  return url.slice(base.length);
}

/** Whether bytes are the file the hash list names at `url`. */
function verifies(anchor: Anchor, url: string): (bytes: Uint8Array) => boolean {
  return (bytes) => {
    try {
      anchor.check(url, bytes);
      return true;
    } catch {
      return false;
    }
  };
}

/**
 * hls.js' loader: every file through the session's sources (NFX-17 §4.3), verified before
 * hls.js sees a byte; the master playlist through `masterText` (its text, once verified, cut
 * to the session's renditions). A media playlist also tells the sources each file's
 * rendition and media time.
 */
function sourcedLoader(
  anchor: Anchor,
  sources: SessionSources,
  onVerified: (sha256: string, url: string, bytes: number, source: string) => void,
  masterText: (url: string, text: string) => string,
  onPlaylist: (text: string, rendition: string | null) => void,
): new (config: HlsConfig) => Loader<LoaderContext> {
  return class SourcedLoader implements Loader<LoaderContext> {
    context: LoaderContext | null = null;
    stats: LoaderStats = new LoadStats();
    #ctl: AbortController | null = null;

    destroy(): void {
      this.abort();
      this.context = null;
    }

    abort(): void {
      if (this.#ctl !== null && !this.stats.aborted) {
        this.stats.aborted = true;
        this.#ctl.abort();
      }
    }

    load(context: LoaderContext, _config: LoaderConfiguration, callbacks: LoaderCallbacks<LoaderContext>): void {
      this.context = context;
      const stats = this.stats;
      stats.loading.start = performance.now();
      const ctl = new AbortController();
      this.#ctl = ctl;
      const url = context.url;
      const wantText = context.responseType !== 'arraybuffer';
      const fail = (why: string): void => {
        if (!stats.aborted) callbacks.onError({ code: 0, text: `nfx: ${why}` }, context, null, stats);
      };
      let path: string;
      try {
        path = pathUnder(anchor, url);
      } catch (e) {
        queueMicrotask(() => fail(message(e)));
        return;
      }
      sources.get(path, verifies(anchor, url), ctl.signal).then(
        ({ bytes, source, firstByteMs, totalMs }) => {
          if (stats.aborted) return;
          // The fetcher's own timing, so hls.js's bandwidth estimate sees the transfer time and
          // not an instant body after a long wait for the first byte.
          const end = Math.max(performance.now(), stats.loading.start + totalMs);
          stats.loading.first = Math.min(end - 1, stats.loading.start + firstByteMs);
          stats.loading.end = end;
          stats.loaded = bytes.byteLength;
          stats.total = bytes.byteLength;
          stats.chunkCount = 1;
          let sha: string;
          try {
            sha = anchor.check(url, bytes);
          } catch (e) {
            fail(message(e));
            return;
          }
          onVerified(sha, url, bytes.byteLength, source);
          let data: string | ArrayBuffer = bytes.slice().buffer;
          if (wantText) {
            try {
              const text = new TextDecoder('utf-8', { fatal: true }).decode(bytes);
              if (sha === anchor.master) data = masterText(url, text);
              else {
                const rendition = anchor.renditionOf(url);
                sources.learnPlaylist(text, rendition);
                onPlaylist(text, rendition);
                data = text;
              }
            } catch (e) {
              // Verified bytes hls.js must still not see: an error, never data.
              fail(message(e));
              return;
            }
          }
          callbacks.onSuccess({ url, data }, stats, context, null);
        },
        (e: unknown) => fail(message(e)),
      );
    }
  };
}
