/**
 * Signaling over Nostr (NFX-10 §6): how mesh peers find each other and exchange WebRTC
 * offers and answers through ordinary Nostr relays, with no tracker and no TURN.
 *
 * - `NostrSignaler`, one per `open()` session: a fresh random session key (never a user's),
 *   the relay sockets (`RelayPool`), and `factory`, which p2p-media-loader calls once per
 *   stream swarm through `signalingClientFactory` (the hook web/player/engine adds).
 * - `RoomClient`, one per stream swarm: joins the swarm's room, announces presence every
 *   30 s, and negotiates peer connections: the lower session key offers (NFX-10 §6.6), each
 *   SDP complete (ICE gathering finished) and NIP-44 encrypted to its receiver. A peer's
 *   SDP reaches `setRemoteDescription` through the session's `remoteCandidates` filter
 *   (./remote-sdp.ts; `all`, the default, passes it as it is). When the session's STUN found
 *   no mapping (or it asks no server), a connection may also ask a seeder's STUN server at
 *   that peer's own address (`stunFallback`, ./stun-fallback.ts, NFX-10 §1). With
 *   `relayStun` (./relay-stun.ts), each connection also asks the STUN servers the session's
 *   relays named for themselves so far, after the page's own and before the creator's. It
 *   claims a peer from the engine before negotiating and reports each peer connected or
 *   failed, so the engine keeps its peer de-duplication and limits.
 *
 * The file channel (NFX-10 §6.10): on a stream-room connection the offerer opens an
 * `nfx-files/1` channel once the first is open, never with the offer, and either side takes a
 * channel of that label, by its label alone, as the connection's file channel: it goes to the
 * session's `onFileChannel` (./file-peer.ts reads it), never to p2p-media-loader.
 *
 * The video room (NFX-10 §6.9, `NostrSignaler.videoRoom`): a `RoomClient` in the room named by
 * the manifest's address, which a page joins before it holds the hash list. There it offers
 * only while it wants start-up files, whatever the order of keys, only to present peers it is
 * not connected to, at most `VIDEO_PENDING_OFFERS` pending, picked at random; each offer
 * carries the file channel alone, which goes to `onFileChannel` (never to the engine). It
 * answers no offer there: a page that serves no start-up files does not. A file channel ends
 * with its connection: a connection whose ICE has failed for good closes it (and a video-room
 * connection is let go), while a `disconnected` one, which may recover, is waited for.
 *
 * A peer that sent bytes that do not verify is dropped for the session (`dropPeer`, NFX-10
 * §6.10): every connection to its session key closes, in every room, the engine's included,
 * and no offer or answer is exchanged with it again.
 *
 * Every event is built, signed, checked and decrypted by nfx-proto in WASM (MeshSession,
 * MeshRoom), the same code native peers use. Every event is signed when it is sent: stock
 * relays refuse ephemeral events older than about 60 s. Relays and events are untrusted:
 * everything a stranger can make this hold is bounded (`LIMITS`).
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */
import { PeerConnectError } from 'p2p-media-loader-core';

import { MeshRoom, MeshSession } from '../out/wasm/nfx_wasm.js';

import { LABEL as FILE_CHANNEL_LABEL, MIN_PEER_MESSAGE } from './file-channel';

import type { RemoteCandidates } from './api';
import type { RelayStunBook } from './relay-stun';
import { filterRemoteSdpCounted } from './remote-sdp';
import type { StunFallbackBook } from './stun-fallback';
import {
  ANSWER_NEWCOMERS_EVERY_MS,
  type Closable,
  DroppedPeers,
  LIMITS,
  OfferBackoff,
  PresenceBook,
  PresenceClock,
  PRESENCE_MIN_GAP_MS,
  SeenIds,
  SenderLimiter,
  closeConnection,
  endsWithConnection,
  eventHead,
  eventId,
  isServerReflexive,
  nowSeconds,
  offersTo,
  overBytes,
} from './signal-book';

export { ANSWER_NEWCOMERS_EVERY_MS, LIMITS, PRESENCE_MIN_GAP_MS, PresenceBook, PresenceClock, SeenIds, SenderLimiter, eventId, nowSeconds, offersTo };

/** NFX-10 §6 constants the library uses (nfx-proto holds the same). */
export const PRESENCE_INTERVAL_MS = 30_000;
export const KIND_SIGNAL = 25050;
export const PROTOCOL = 'nfx-mesh/1';
/** A video room's offers of ours pending at once, at most (NFX-10 §6.9). */
export const VIDEO_PENDING_OFFERS = 3;
const FRESH_SECONDS = 60;
const DEFAULT_ICE_GATHERING_TIMEOUT_MS = 5_000;
/**
 * Gathering ends this long after the first server-reflexive candidate (decision record 0111): the
 * NAT mapping is known then, and one STUN server that never answers (its host down) no longer
 * holds every connection for the whole gathering timeout. Long enough for the other servers'
 * answers to the same probe, which arrive within a round trip of the first.
 */
const EARLY_GATHER_AFTER_SRFLX_MS = 300;
const DEFAULT_CONNECTION_TIMEOUT_MS = 15_000;
const RECONNECT_MIN_MS = 1_000;
const RECONNECT_MAX_MS = 30_000;
/** A socket must stay open this long before its reconnect backoff starts over. */
const RECONNECT_STABLE_MS = 30_000;
/** At most this many relay notices logged per socket per minute. */
const LOG_PER_MINUTE = 6;
/** On close, how long a socket waits for the relay to acknowledge (OK) what it sent last. */
const CLOSE_GRACE_MS = 2_000;

function random(n: number): Uint8Array {
  const b = new Uint8Array(n);
  crypto.getRandomValues(b);
  return b;
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

// ---- relays --------------------------------------------------------------------------------

type Filter = () => Record<string, unknown>;

interface Sub {
  filter: Filter;
  onEvent: (eventJson: string) => void;
}

/** One relay's socket, opened while any subscription needs it, reopened with backoff. */
class RelaySocket {
  #ws: WebSocket | null = null;
  #timer: ReturnType<typeof setTimeout> | null = null;
  #backoff = RECONNECT_MIN_MS;
  #openedAt = 0;
  #closed = false;
  #logged = { minute: 0, count: 0 };
  /** Ids of events sent on this socket that the relay has not acknowledged yet (at most a few). */
  readonly #unacked = new Set<string>();
  #finish: (() => void) | null = null;

  constructor(
    readonly url: string,
    private readonly pool: RelayPool,
  ) {}

  get open(): boolean {
    return this.#ws?.readyState === WebSocket.OPEN;
  }

  ensure(): void {
    if (this.#closed || this.#ws !== null || this.#timer !== null) return;
    let ws: WebSocket;
    try {
      ws = new WebSocket(this.url);
    } catch (e) {
      this.pool.log(`relay ${this.url}: ${message(e)}`);
      this.#retry();
      return;
    }
    this.#ws = ws;
    ws.onopen = () => {
      this.#openedAt = Date.now();
      for (const [id, sub] of this.pool.subs) this.send(['REQ', id, sub.filter()]);
      this.pool.opened(this);
    };
    ws.onmessage = (m: MessageEvent) => {
      const text = typeof m.data === 'string' ? m.data : '';
      if (text.length === 0 || overBytes(text, LIMITS.maxMessage)) return;
      let msg: unknown;
      try {
        msg = JSON.parse(text);
      } catch {
        return;
      }
      if (!Array.isArray(msg)) return;
      if (msg[0] === 'OK' && typeof msg[1] === 'string' && this.#unacked.delete(msg[1]) && this.#unacked.size === 0) {
        this.#finish?.();
      }
      if (this.#closed) return;
      if (msg[0] === 'EVENT' && typeof msg[1] === 'string' && msg[2] !== null && typeof msg[2] === 'object') {
        this.pool.subs.get(msg[1])?.onEvent(JSON.stringify(msg[2]));
      } else if (msg[0] === 'OK' && msg[2] === false && typeof msg[1] === 'string' && this.pool.sentRecently(msg[1])) {
        this.#log(`relay ${this.url} refused an event: ${String(msg[3] ?? '').slice(0, 200)}`);
      } else if (msg[0] === 'CLOSED' && typeof msg[1] === 'string' && this.pool.subs.has(msg[1])) {
        this.#log(`relay ${this.url} closed a subscription: ${String(msg[2] ?? '').slice(0, 200)}`);
      }
    };
    ws.onclose = () => {
      if (this.#ws !== ws) return;
      this.#ws = null;
      // A relay that accepts and drops at once is retried with a growing wait, not every second.
      if (this.#openedAt !== 0 && Date.now() - this.#openedAt >= RECONNECT_STABLE_MS) this.#backoff = RECONNECT_MIN_MS;
      this.#openedAt = 0;
      this.#retry();
    };
    ws.onerror = () => {
      // onclose follows
    };
  }

  #log(m: string): void {
    const minute = Math.floor(Date.now() / 60_000);
    if (this.#logged.minute !== minute) this.#logged = { minute, count: 0 };
    if (++this.#logged.count <= LOG_PER_MINUTE) this.pool.log(m);
  }

  #retry(): void {
    if (this.#closed || this.pool.subs.size === 0) return;
    const wait = this.#backoff;
    this.#backoff = Math.min(this.#backoff * 2, RECONNECT_MAX_MS);
    this.#timer = setTimeout(() => {
      this.#timer = null;
      this.ensure();
    }, wait);
  }

  send(msg: unknown[]): boolean {
    if (!this.open || this.#closed) return false;
    try {
      this.#ws!.send(JSON.stringify(msg));
    } catch {
      return false;
    }
    const id = msg[0] === 'EVENT' ? (msg[1] as { id?: unknown } | null)?.id : undefined;
    if (typeof id === 'string') {
      this.#unacked.add(id);
      if (this.#unacked.size > 16) this.#unacked.delete(this.#unacked.values().next().value as string);
    }
    return true;
  }

  /**
   * Close for good. Sends nothing more; an open socket first waits (at most CLOSE_GRACE_MS)
   * for the relay to acknowledge what it sent last, such as a room's `disconnect`, so that is
   * not lost to the close.
   */
  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    if (this.#timer !== null) clearTimeout(this.#timer);
    this.#timer = null;
    const ws = this.#ws;
    const finish = (): void => {
      this.#finish = null;
      if (grace !== null) clearTimeout(grace);
      this.#ws = null;
      if (ws) {
        ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
        try {
          ws.close();
        } catch {
          // closing anyway
        }
      }
    };
    let grace: ReturnType<typeof setTimeout> | null = null;
    if (ws !== null && ws.readyState === WebSocket.OPEN && this.#unacked.size > 0) {
      ws.onopen = null;
      ws.onclose = finish;
      this.#finish = finish;
      grace = setTimeout(finish, CLOSE_GRACE_MS);
    } else {
      finish();
    }
  }
}

/** The session's relays: one socket each, shared by its rooms; events go to all of them. */
export class RelayPool {
  readonly subs = new Map<string, Sub>();
  readonly #sockets: RelaySocket[];
  readonly #onOpen = new Set<(send: (eventJson: string) => void) => void>();
  /** Ids of the events this session sent lately, so only refusals of ours are logged. */
  readonly #sent = new Set<string>();
  #seq = 0;
  #destroyed = false;

  constructor(
    relays: readonly string[],
    readonly log: (m: string) => void,
  ) {
    this.#sockets = relays.map((url) => new RelaySocket(url, this));
  }

  /** Subscribe on every relay; `filter` is evaluated at each REQ (so `since` stays fresh). */
  subscribe(
    filter: Filter,
    onEvent: (eventJson: string) => void,
    onOpen: (send: (eventJson: string) => void) => void,
  ): () => void {
    if (this.#destroyed) return () => {};
    const id = `nfx-mesh-${++this.#seq}`;
    this.subs.set(id, { filter, onEvent });
    this.#onOpen.add(onOpen);
    for (const s of this.#sockets) {
      if (s.open) s.send(['REQ', id, filter()]);
      else s.ensure();
    }
    return () => {
      if (!this.subs.delete(id)) return;
      this.#onOpen.delete(onOpen);
      for (const s of this.#sockets) s.send(['CLOSE', id]);
      if (this.subs.size === 0) this.#closeSockets();
    };
  }

  /** A socket (re)opened: each room may send its presence to that socket alone. */
  opened(socket: RelaySocket): void {
    const send = (eventJson: string): void => {
      const event = this.#parse(eventJson);
      if (event !== null) socket.send(['EVENT', event]);
    };
    for (const f of [...this.#onOpen]) f(send);
  }

  sentRecently(id: string): boolean {
    return this.#sent.has(id);
  }

  #parse(eventJson: string): { id?: unknown } | null {
    try {
      const event = JSON.parse(eventJson) as { id?: unknown };
      if (typeof event.id === 'string') {
        this.#sent.add(event.id);
        if (this.#sent.size > 64) this.#sent.delete(this.#sent.values().next().value as string);
      }
      return event;
    } catch {
      return null;
    }
  }

  /** Send a signed event to every open relay; how many took it. Never queued (NFX-10 §6.4). */
  publish(eventJson: string): number {
    const event = this.#parse(eventJson);
    if (event === null) return 0;
    let sent = 0;
    for (const s of this.#sockets) if (s.send(['EVENT', event])) sent += 1;
    return sent;
  }

  get openCount(): number {
    return this.#sockets.filter((s) => s.open).length;
  }

  #closeSockets(): void {
    for (const s of this.#sockets) s.close();
    this.#sockets.splice(0, this.#sockets.length, ...this.#sockets.map((s) => new RelaySocket(s.url, this)));
  }

  destroy(): void {
    this.#destroyed = true;
    this.subs.clear();
    this.#onOpen.clear();
    this.#sent.clear();
    for (const s of this.#sockets) s.close();
  }
}

// ---- the engine hook's types (p2p-media-loader-core as patched by web/player/engine) -------

/** What the engine gives a signaling client for one stream swarm. */
export interface SignalingContext {
  infoHash: string;
  streamSwarmId: string;
  peerId: string;
  rtcConfig: () => RTCConfiguration | undefined;
  channelConfig?: RTCDataChannelInit;
  claimPeer: (peerId: string) => boolean;
  shouldGenerateOffers: () => boolean;
  offerTimeout?: () => number;
  iceGatheringTimeout?: () => number;
  connectionTimeout?: () => number;
}

interface ClientEvents {
  peerConnected: (e: { peerId: string; connection: RTCPeerConnection; channel: RTCDataChannel }) => void;
  peerConnectFailed: (e: { peerId: string; error: PeerConnectError }) => void;
  warning: (w: unknown) => void;
  error: (e: unknown) => void;
}

/** Counters a page can read (`MeshStats` carries the relays). */
export interface SignalerStats {
  sent: number;
  received: number;
  offers: number;
  answers: number;
}

// ---- the session -----------------------------------------------------------------------------

/** One session's Nostr signaling: its key, its relays, and a client per stream swarm. */
export class NostrSignaler {
  readonly session: MeshSession;
  readonly pool: RelayPool;
  readonly stats: SignalerStats = { sent: 0, received: 0, offers: 0, answers: 0 };
  readonly #rooms = new Set<RoomClient>();
  readonly #dropped = new DroppedPeers<Closable>();
  #destroyed = false;
  /**
   * Given each file channel a connection of this session carries (NFX-10 §6.10), with the
   * peer's session key; null (the default): such a channel is closed.
   */
  onFileChannel: ((peer: string, channel: RTCDataChannel, room: 'stream' | 'video') => void) | null = null;

  constructor(
    readonly relays: readonly string[],
    readonly log: (m: string) => void,
    /** Which candidates of a peer's SDP reach `setRemoteDescription` (./remote-sdp.ts). */
    readonly remoteCandidates: RemoteCandidates = 'all',
    /** What to try when this session's own STUN fails; null (the default) for nothing. */
    readonly stunFallback: StunFallbackBook | null = null,
    /** The STUN servers the relays name for themselves; null (the default): not asked. */
    readonly relayStun: RelayStunBook | null = null,
  ) {
    this.session = newSession();
    this.pool = new RelayPool(relays, log);
  }

  /**
   * Join the video room of the manifest at `manifestA` (NFX-10 §6.9). `wanting` says whether
   * the page still wants start-up files (it offers only then), `connected` whether it already
   * reaches a peer (in any room). Its file channels go to `onFileChannel`.
   */
  videoRoom(
    manifestA: string,
    o: {
      rtcConfig: () => RTCConfiguration | undefined;
      wanting: () => boolean;
      connected: (peer: string) => boolean;
      iceGatheringTimeout?: () => number;
      connectionTimeout?: () => number;
    },
  ): RoomClient {
    const ctx: SignalingContext = {
      infoHash: '',
      streamSwarmId: MeshRoom.videoRoomId(manifestA),
      peerId: this.session.pubkey,
      rtcConfig: o.rtcConfig,
      claimPeer: (peer) => !o.connected(peer),
      shouldGenerateOffers: o.wanting,
      ...(o.iceGatheringTimeout ? { iceGatheringTimeout: o.iceGatheringTimeout } : {}),
      ...(o.connectionTimeout ? { connectionTimeout: o.connectionTimeout } : {}),
    };
    const client = new RoomClient(ctx, this, () => this.#rooms.delete(client), 'video');
    if (!this.#destroyed) this.#rooms.add(client);
    return client;
  }

  /** p2p-media-loader's `signalingClientFactory`: one client per stream swarm. */
  readonly factory = (ctx: SignalingContext): RoomClient => {
    const client = new RoomClient(ctx, this, () => this.#rooms.delete(client));
    if (!this.#destroyed) this.#rooms.add(client);
    return client;
  };

  get destroyed(): boolean {
    return this.#destroyed;
  }

  /**
   * `peer` sent bytes that do not verify (NFX-10 §6.10, NFX-05 §4): close every connection to
   * it, in every room (the engine's too: closing the peer connection ends its peer), and make
   * none with it again this session.
   */
  dropPeer(peer: string): void {
    this.#dropped.drop(peer);
    for (const r of this.#rooms) r.dropPeer(peer);
    this.log(`mesh: ${peer.slice(0, 12)}… dropped for the session`);
  }

  /** Whether `peer` was dropped for the session. */
  isDropped(peer: string): boolean {
    return this.#dropped.has(peer);
  }

  /**
   * A connection to `peer` the session makes: held, to close (telling its watchers, the
   * engine's included) if `peer` is dropped; false (closed) if it was.
   */
  track(peer: string, pc: RTCPeerConnection): boolean {
    return this.#dropped.track(peer, {
      get connectionState() {
        return pc.connectionState;
      },
      close: () => closeConnection(pc),
    });
  }

  /** Close every room (sending their `disconnect`s first) and the relay sockets. */
  destroy(): void {
    if (this.#destroyed) return;
    this.#destroyed = true;
    this.#dropped.clear();
    for (const r of [...this.#rooms]) r.destroy();
    this.pool.destroy();
    this.relayStun?.destroy();
    this.session.free();
  }
}

function newSession(): MeshSession {
  // A random 32 bytes is a valid key but with probability ~2^-128; try again if not.
  for (;;) {
    try {
      return new MeshSession(random(32), random(16));
    } catch {
      // out of range: draw again
    }
  }
}

interface Negotiation {
  role: 'offerer' | 'answerer';
  pc: RTCPeerConnection;
  /** It also asks a fallback STUN server, so its gathering says nothing of the session's own. */
  fallback: boolean;
  /** The offer's event id, once sent (offerer). */
  offerId: string | null;
  /** Hands the answer's SDP to the waiting offerer. */
  answer: ((sdp: string) => void) | null;
  /** Set when the negotiation is dropped without failing the peer's claim (glare). */
  superseded: boolean;
  /** Ends every wait of the negotiation at once (glare, destroy). */
  abort: AbortController;
}

/** A promise that also rejects when `signal` aborts, and cleans up after itself either way. */
function abortable<T>(signal: AbortSignal, run: (resolve: (v: T) => void, reject: (e: Error) => void) => () => void): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    if (signal.aborted) return reject(new Error('aborted'));
    let cleanup: () => void = () => {};
    const onAbort = (): void => {
      cleanup();
      reject(new Error('aborted'));
    };
    signal.addEventListener('abort', onAbort, { once: true });
    cleanup = run(
      (v) => {
        signal.removeEventListener('abort', onAbort);
        cleanup();
        resolve(v);
      },
      (e) => {
        signal.removeEventListener('abort', onAbort);
        cleanup();
        reject(e);
      },
    );
  });
}

/** One stream swarm's room: presence, and the offer/answer exchange with its peers. */
export class RoomClient {
  readonly url: string;
  readonly #ctx: SignalingContext;
  readonly #s: NostrSignaler;
  readonly #forget: () => void;
  readonly #listeners = new Map<keyof ClientEvents, Set<(...a: never[]) => void>>();
  readonly #presence = new PresenceBook();
  readonly #seen = new SeenIds();
  readonly #limiter = new SenderLimiter();
  readonly #backoff = new OfferBackoff();
  readonly #negotiating = new Map<string, Negotiation>();
  #room: MeshRoom | null = null;
  #me = '';
  #unsubscribe: (() => void) | null = null;
  #timer: ReturnType<typeof setInterval> | null = null;
  /** When our `connect` may next go out (NFX-10 §6.6), and the one deferred until then. */
  readonly #clock = new PresenceClock(PRESENCE_MIN_GAP_MS, ANSWER_NEWCOMERS_EVERY_MS);
  #due: ReturnType<typeof setTimeout> | null = null;
  #started = false;
  #destroyed = false;

  /** A stream room (the engine's), or a video room (NFX-10 §6.9). */
  readonly kind: 'stream' | 'video';
  /** The video room's connections, by peer: closed with their file channel, or on destroy. */
  readonly #videoConns = new Map<string, RTCPeerConnection>();

  constructor(ctx: SignalingContext, signaler: NostrSignaler, forget: () => void, kind: 'stream' | 'video' = 'stream') {
    this.kind = kind;
    this.#ctx = ctx;
    this.#s = signaler;
    this.#forget = forget;
    this.url = `nostr:${signaler.relays.join(',')}`;
  }

  addEventListener<K extends keyof ClientEvents>(name: K, f: ClientEvents[K]): void {
    let set = this.#listeners.get(name);
    if (!set) this.#listeners.set(name, (set = new Set()));
    set.add(f as (...a: never[]) => void);
  }

  removeEventListener<K extends keyof ClientEvents>(name: K, f: ClientEvents[K]): void {
    this.#listeners.get(name)?.delete(f as (...a: never[]) => void);
  }

  #emit<K extends keyof ClientEvents>(name: K, arg: Parameters<ClientEvents[K]>[0]): void {
    if (this.#destroyed) return;
    for (const f of [...(this.#listeners.get(name) ?? [])]) {
      try {
        (f as (a: typeof arg) => void)(arg);
      } catch (e) {
        globalThis.reportError?.(e);
      }
    }
  }

  start(): void {
    if (this.#started || this.#destroyed || this.#s.destroyed) return;
    this.#started = true;
    this.#room = new MeshRoom(this.#ctx.streamSwarmId);
    this.#me = this.#s.session.pubkey;
    const room = this.#room.pubkey;
    this.#unsubscribe = this.#s.pool.subscribe(
      () => ({ kinds: [KIND_SIGNAL], '#P': [room], since: nowSeconds() - FRESH_SECONDS }),
      (json) => this.#onEvent(json),
      (send) => this.#announce(send),
    );
    this.#announceAll();
    this.#timer = setInterval(() => {
      this.#presence.prune(nowSeconds());
      this.#announceAll();
    }, PRESENCE_INTERVAL_MS);
    this.#s.log(`mesh: nostr room ${room.slice(0, 12)}… for ${this.#ctx.streamSwarmId}`);
  }

  /**
   * Our presence, signed now, to every relay already open (never queued), or with `send` to
   * the one relay that just opened.
   */
  #announce(send?: (eventJson: string) => void): void {
    if (this.#destroyed || this.#room === null) return;
    const ev = this.#s.session.connect(this.#room, nowSeconds());
    if (send) send(ev);
    else this.#publish(ev);
  }

  /**
   * Our presence to every relay, now, or once `PRESENCE_MIN_GAP_MS` has passed since the last
   * one: a presence due sooner is deferred, never dropped, and one deferred serves every
   * reason for it met meanwhile.
   */
  #announceAll(): void {
    if (this.#destroyed || this.#room === null) return;
    const wait = this.#clock.wait(Date.now());
    if (wait > 0) {
      this.#due ??= setTimeout(() => {
        this.#due = null;
        this.#announceAll();
      }, wait);
      return;
    }
    if (this.#due !== null) clearTimeout(this.#due);
    this.#due = null;
    this.#clock.sent(Date.now());
    this.#announce();
  }

  /**
   * A newcomer is to offer (its key is lower) and heard nothing of this session yet: relays
   * keep no ephemeral event, so without this it waits for our next round, up to 30 s. Our
   * presence goes out of turn, at most once per `ANSWER_NEWCOMERS_EVERY_MS`, and only with
   * room for another peer (NFX-10 §6.6). Not in a video room: there only a session that
   * serves start-up files tells newcomers (§6.9), and a page serves none.
   */
  #answerNewcomer(peer: string): void {
    if (this.kind === 'video') return;
    if (offersTo(this.#me, peer) || this.#negotiating.has(peer)) return;
    if (this.#negotiating.size >= LIMITS.negotiationsPerRoom || !this.#ctx.shouldGenerateOffers()) return;
    if (this.#clock.answer(Date.now())) this.#announceAll();
  }

  #publish(eventJson: string): void {
    if (this.#s.pool.publish(eventJson) > 0) this.#s.stats.sent += 1;
  }

  #onEvent(json: string): void {
    if (this.#destroyed || this.#room === null) return;
    // Our own events come back from every relay: dropped before any verification. Only ids of
    // events that verified are remembered, so a relay cannot hide a real event by sending a
    // forgery under its id first.
    const head = eventHead(json);
    if (head === null || head.pubkey === this.#me || this.#seen.has(head.id)) return;
    let r: { ignored?: string; type?: string; id: string; sender: string; expiration?: number; content?: string; offer?: string; created_at: number };
    try {
      r = JSON.parse(this.#s.session.read(this.#room, json, nowSeconds())) as typeof r;
    } catch {
      return; // invalid (NFX-10 §6.5): dropped
    }
    if (r.ignored !== undefined) return;
    this.#seen.add(r.id);
    this.#s.stats.received += 1;
    const now = nowSeconds();
    switch (r.type) {
      case 'connect': {
        const newcomer = !this.#presence.present(r.sender, now);
        if (this.#presence.add(r.sender, r.created_at, r.expiration ?? 0, now)) {
          this.#maybeOffer(r.sender);
          if (newcomer) this.#answerNewcomer(r.sender);
        }
        break;
      }
      case 'disconnect':
        this.#presence.add(r.sender, r.created_at, null, now);
        this.#s.stunFallback?.forget(r.sender);
        break;
      case 'offer':
        this.#onOffer(r.sender, r.id, r.content ?? '');
        break;
      case 'answer':
        this.#onAnswer(r.sender, r.offer ?? '', r.content ?? '');
        break;
    }
  }

  /**
   * On a peer's presence: offer if this session's key is the lower one, the room has a free
   * negotiation and fewer than `LIMITS.pendingOffersPerRoom` offers of ours are pending (so a
   * crowd of keys that never answer cannot take the slots answering needs), and no failed
   * offer to that peer is still backing off.
   */
  #maybeOffer(peer: string): void {
    const video = this.kind === 'video';
    if (this.#s.isDropped(peer)) return;
    if (this.#negotiating.has(peer) || (!video && !offersTo(this.#me, peer))) return;
    if (video && this.#videoConns.has(peer)) return;
    if (this.#negotiating.size >= LIMITS.negotiationsPerRoom) return;
    let offering = 0;
    for (const n of this.#negotiating.values()) if (n.role === 'offerer') offering += 1;
    const cap = video ? VIDEO_PENDING_OFFERS : LIMITS.pendingOffersPerRoom;
    if (offering >= cap || !this.#backoff.allowed(peer, Date.now())) return;
    if (!this.#ctx.shouldGenerateOffers() || !this.#ctx.claimPeer(peer)) return;
    void this.#offer(peer);
  }

  #open(sender: string, content: string): string | null {
    if (!this.#limiter.take(sender, Date.now())) return null;
    try {
      return this.#s.session.open(sender, content);
    } catch {
      return null;
    }
  }

  /**
   * A video room: offer to more of its present peers, picked at random, up to the pending
   * cap (the file channel's provider asks when every peer has failed a file).
   */
  offerMore(): void {
    if (this.kind !== 'video' || this.#destroyed || this.#room === null) return;
    const peers = this.#presence.presentPeers(nowSeconds());
    for (let i = peers.length - 1; i > 0; i--) {
      const j = Math.floor(Math.random() * (i + 1));
      [peers[i], peers[j]] = [peers[j]!, peers[i]!];
    }
    for (const p of peers) this.#maybeOffer(p);
  }

  #onOffer(peer: string, offerId: string, content: string): void {
    // A page serves no start-up files, so it answers no video-room offer (NFX-10 §6.9).
    if (this.kind === 'video' || this.#s.isDropped(peer)) return;
    const held = this.#negotiating.get(peer);
    if (held && (held.role === 'answerer' || offersTo(this.#me, peer))) return; // ours stands, or a repeat
    if (!held && this.#negotiating.size >= LIMITS.negotiationsPerRoom) return;
    const sdp = this.#open(peer, content);
    if (sdp === null) return;
    if (held) {
      // Glare, and the peer's key is lower: its offer stands. Drop ours, keep the claim.
      held.superseded = true;
      this.#negotiating.delete(peer);
      held.abort.abort();
      held.pc.close();
    } else if (!this.#ctx.claimPeer(peer)) {
      return;
    }
    void this.#answer(peer, offerId, sdp);
  }

  #onAnswer(peer: string, offerId: string, content: string): void {
    const held = this.#negotiating.get(peer);
    if (!held || held.role !== 'offerer' || held.offerId !== offerId || held.answer === null) return;
    const sdp = this.#open(peer, content);
    if (sdp === null) return;
    this.#s.stunFallback?.signaled(peer, sdp);
    const deliver = held.answer;
    held.answer = null;
    deliver(sdp);
  }

  /** A negotiation for `peer`, registered; null (and the claim released) if no peer connection could be made. */
  #begin(peer: string, role: Negotiation['role'], offerId: string | null): Negotiation | null {
    let pc: RTCPeerConnection;
    let extra: string[] = [];
    try {
      let config = this.#ctx.rtcConfig();
      const relayStun = this.#s.relayStun;
      if (relayStun !== null) {
        // Its own, then the relays' known so far, then the creator's; at most 4 in the session.
        const configured = (config?.iceServers ?? []).flatMap((i) => (typeof i.urls === 'string' ? [i.urls] : i.urls));
        config = { ...config, iceServers: relayStun.serversFor(configured).map((urls) => ({ urls })) };
      }
      extra = this.#s.stunFallback?.serversFor(peer, nowSeconds(), relayStun?.asked) ?? [];
      relayStun?.noteAsked(extra);
      pc = new RTCPeerConnection(
        extra.length === 0 ? config : { ...config, iceServers: [...(config?.iceServers ?? []), ...extra.map((urls) => ({ urls }))] },
      );
    } catch (e) {
      this.#release(peer, e);
      return null;
    }
    // Held, to close if the peer is dropped for the session; closed now if it was meanwhile.
    if (!this.#s.track(peer, pc)) {
      this.#release(peer, new Error('dropped for the session'));
      return null;
    }
    if (extra.length > 0) this.#s.pool.log(`mesh: no STUN mapping: also asking ${extra.length} seeder STUN server(s) for one peer`);
    // The peer's file channel, whenever it opens it: by its label alone, for the connection's life.
    pc.addEventListener('datachannel', (e: RTCDataChannelEvent) => {
      if (e.channel.label === FILE_CHANNEL_LABEL) this.#fileChannel(peer, e.channel, pc);
    });
    const n: Negotiation = { role, pc, fallback: extra.length > 0, offerId, answer: null, superseded: false, abort: new AbortController() };
    this.#negotiating.set(peer, n);
    return n;
  }

  async #offer(peer: string): Promise<void> {
    const n = this.#begin(peer, 'offerer', null);
    if (n === null) return;
    const { pc } = n;
    try {
      const video = this.kind === 'video';
      // In a video room the file channel is the only channel, opened with the offer.
      const channel = video ? pc.createDataChannel(FILE_CHANNEL_LABEL) : pc.createDataChannel('webtorrent', this.#ctx.channelConfig);
      channel.binaryType = 'arraybuffer';
      await pc.setLocalDescription(await pc.createOffer());
      await this.#gathered(pc, n.abort.signal);
      this.#check(n, peer);
      this.#noteGathered(n);
      const ev = this.#s.session.offer(this.#room!, peer, pc.localDescription!.sdp, random(32), nowSeconds());
      n.offerId = eventId(ev);
      // Armed before the offer goes out: its answer cannot come sooner.
      const answer = abortable<string>(n.abort.signal, (resolve, reject) => {
        const timer = setTimeout(() => reject(new Error('no answer in time')), LIMITS.answerTimeoutMs);
        n.answer = resolve;
        return () => {
          clearTimeout(timer);
          n.answer = null;
        };
      });
      answer.catch(() => {}); // awaited below; a rejection before then is not unhandled
      this.#publish(ev);
      this.#s.stats.offers += 1;
      this.#s.log(`mesh: nostr offer to ${peer.slice(0, 12)}…`);
      const sdp = await answer;
      this.#check(n, peer);
      await pc.setRemoteDescription({ type: 'answer', sdp: this.#remote(peer, sdp) });
      const open = await this.#connected(pc, channel, n.abort.signal);
      this.#check(n, peer);
      this.#negotiating.delete(peer);
      this.#backoff.connected(peer);
      if (video) {
        this.#videoConns.set(peer, pc);
        open.addEventListener('close', () => {
          if (this.#videoConns.get(peer) === pc) this.#videoConns.delete(peer);
          pc.close();
        });
        this.#fileChannel(peer, open, pc);
        return;
      }
      this.#emit('peerConnected', { peerId: peer, connection: pc, channel: open });
      // The offerer opens the file channel once the first is open (NFX-10 §6.10).
      if (this.#s.onFileChannel !== null) {
        try {
          this.#fileChannel(peer, pc.createDataChannel(FILE_CHANNEL_LABEL), pc);
        } catch {
          // a closed connection: nothing to open
        }
      }
    } catch (e) {
      if (!n.superseded && !this.#destroyed) this.#backoff.failed(peer, Date.now());
      this.#failed(n, peer, e);
    }
  }

  async #answer(peer: string, offerId: string, offerSdp: string): Promise<void> {
    this.#s.stunFallback?.signaled(peer, offerSdp);
    const n = this.#begin(peer, 'answerer', offerId);
    if (n === null) return;
    const { pc } = n;
    const channelP = this.#connected(pc, null, n.abort.signal);
    channelP.catch(() => {}); // awaited below
    try {
      await pc.setRemoteDescription({ type: 'offer', sdp: this.#remote(peer, offerSdp) });
      await pc.setLocalDescription(await pc.createAnswer());
      await this.#gathered(pc, n.abort.signal);
      this.#check(n, peer);
      this.#noteGathered(n);
      const ev = this.#s.session.answer(this.#room!, peer, offerId, pc.localDescription!.sdp, random(32), nowSeconds());
      this.#publish(ev);
      this.#s.stats.answers += 1;
      this.#s.log(`mesh: nostr answer to ${peer.slice(0, 12)}…`);
      const open = await channelP;
      this.#check(n, peer);
      this.#negotiating.delete(peer);
      this.#emit('peerConnected', { peerId: peer, connection: pc, channel: open });
    } catch (e) {
      this.#failed(n, peer, e);
    }
  }

  /**
   * A peer's SDP as this session's ICE agent may take it (`remoteCandidates`). Under
   * `global`, a line is logged when a candidate was dropped or none is left (counts only,
   * never an address).
   */
  #remote(peer: string, sdp: string): string {
    if (this.#s.remoteCandidates === 'all') return sdp;
    const f = filterRemoteSdpCounted(sdp, this.#s.remoteCandidates);
    if (f.dropped > 0 || f.kept === 0) {
      this.#s.log(`mesh: nostr SDP from ${peer.slice(0, 12)}…: ${f.kept} candidate(s) kept, ${f.dropped} dropped (remoteCandidates: global)`);
    }
    return f.sdp;
  }

  /** What a gathering with only the session's own servers says of them (`stunFallback`). */
  #noteGathered(n: Negotiation): void {
    if (!n.fallback) this.#s.stunFallback?.gathered(n.pc.localDescription?.sdp ?? '');
  }

  /** Throws unless `n` is still this peer's live negotiation. */
  #check(n: Negotiation, peer: string): void {
    if (this.#destroyed) throw new Error('signaling destroyed');
    if (n.superseded || this.#negotiating.get(peer) !== n) throw new Error('superseded');
  }

  #failed(n: Negotiation, peer: string, e: unknown): void {
    n.abort.abort();
    try {
      n.pc.close();
    } catch {
      // closed already
    }
    if (n.superseded) return; // its claim went to the negotiation that replaced it
    if (this.#negotiating.get(peer) === n) this.#negotiating.delete(peer);
    if (!this.#destroyed) this.#s.log(`mesh: nostr ${n.role === 'offerer' ? 'offer to' : 'answer to'} ${peer.slice(0, 12)}… failed: ${message(e)}`);
    this.#release(peer, e);
  }

  /** Give the engine back its claim on `peer` (`peerConnectFailed`). */
  #release(peer: string, e: unknown): void {
    this.#emit('peerConnectFailed', {
      peerId: peer,
      error: new PeerConnectError('connection-failed', message(e), e),
    });
  }

  /**
   * Wait until ICE gathering is complete (the SDP then carries every candidate), until
   * `EARLY_GATHER_AFTER_SRFLX_MS` after the first server-reflexive candidate, or the timeout.
   */
  #gathered(pc: RTCPeerConnection, signal: AbortSignal): Promise<void> {
    return abortable<void>(signal, (resolve, reject) => {
      let early: ReturnType<typeof setTimeout> | undefined;
      const onState = (): void => {
        if (pc.iceGatheringState === 'complete') resolve();
      };
      const onCandidate = (e: RTCPeerConnectionIceEvent): void => {
        if (e.candidate === null) {
          resolve();
          return;
        }
        if (early === undefined && isServerReflexive(e.candidate)) {
          early = setTimeout(() => resolve(), EARLY_GATHER_AFTER_SRFLX_MS);
        }
      };
      const onSignaling = (): void => {
        if (pc.signalingState === 'closed') reject(new Error('peer connection closed while gathering'));
      };
      const timer = setTimeout(() => resolve(), this.#ctx.iceGatheringTimeout?.() ?? DEFAULT_ICE_GATHERING_TIMEOUT_MS);
      pc.addEventListener('icegatheringstatechange', onState);
      pc.addEventListener('icecandidate', onCandidate);
      pc.addEventListener('signalingstatechange', onSignaling);
      if (pc.iceGatheringState === 'complete') queueMicrotask(resolve);
      return () => {
        clearTimeout(timer);
        if (early !== undefined) clearTimeout(early);
        pc.removeEventListener('icegatheringstatechange', onState);
        pc.removeEventListener('icecandidate', onCandidate);
        pc.removeEventListener('signalingstatechange', onSignaling);
      };
    });
  }

  /** The data channel once open: the offerer's own, or the one the offerer opens. */
  #connected(pc: RTCPeerConnection, own: RTCDataChannel | null, signal: AbortSignal): Promise<RTCDataChannel> {
    return abortable<RTCDataChannel>(signal, (resolve, reject) => {
      let channel: RTCDataChannel | null = null;
      const onOpen = (): void => resolve(channel!);
      const onClose = (): void => reject(new Error('data channel closed before it opened'));
      const onIce = (): void => {
        const st = pc.iceConnectionState;
        if (st === 'failed' || st === 'closed' || st === 'disconnected' || pc.signalingState === 'closed') {
          reject(new Error(`ICE connection ${st}`));
        }
      };
      const bind = (c: RTCDataChannel): void => {
        channel = c;
        c.binaryType = 'arraybuffer';
        c.addEventListener('open', onOpen);
        c.addEventListener('close', onClose);
        c.addEventListener('error', onClose);
        if (c.readyState === 'open') queueMicrotask(onOpen);
        else if (c.readyState === 'closing' || c.readyState === 'closed') queueMicrotask(onClose);
      };
      const onChannel = (e: RTCDataChannelEvent): void => {
        // The file channel is never p2p-media-loader's, whenever it opens.
        if (channel === null && e.channel.label !== FILE_CHANNEL_LABEL) bind(e.channel);
      };
      // The answerer's wait also covers its own answer's gathering and the trip back.
      const wait =
        (this.#ctx.connectionTimeout?.() ?? DEFAULT_CONNECTION_TIMEOUT_MS) +
        (own === null ? (this.#ctx.iceGatheringTimeout?.() ?? DEFAULT_ICE_GATHERING_TIMEOUT_MS) : 0);
      const timer = setTimeout(() => reject(new Error('data channel open timeout')), wait);
      pc.addEventListener('iceconnectionstatechange', onIce);
      pc.addEventListener('signalingstatechange', onIce);
      if (own) bind(own);
      else pc.addEventListener('datachannel', onChannel);
      return () => {
        clearTimeout(timer);
        pc.removeEventListener('iceconnectionstatechange', onIce);
        pc.removeEventListener('signalingstatechange', onIce);
        pc.removeEventListener('datachannel', onChannel);
        if (channel) {
          channel.removeEventListener('open', onOpen);
          channel.removeEventListener('close', onClose);
          channel.removeEventListener('error', onClose);
        }
      };
    });
  }

  /** A file channel of a connection with `peer`: the session's, or closed when it takes none. */
  #fileChannel(peer: string, channel: RTCDataChannel, pc: RTCPeerConnection): void {
    const take = this.#s.onFileChannel;
    // A peer whose `max-message-size` is below the longest `have` with its header gets no
    // file channel (NFX-10 §6.10); the size is known once the SCTP transport is up.
    const tooSmall = (): boolean => (pc.sctp?.maxMessageSize ?? Infinity) < MIN_PEER_MESSAGE;
    if (take === null || this.#destroyed || this.#s.isDropped(peer) || tooSmall()) {
      channel.close();
      return;
    }
    // ICE failed for good: the channel ends now, with its open requests (and a video-room
    // connection with it, by its `close`), not whenever the browser gets round to it.
    endsWithConnection(pc, channel);
    if (channel.readyState !== 'open') {
      channel.addEventListener('open', () => {
        if (tooSmall()) channel.close();
      }, { once: true });
    }
    try {
      take(peer, channel, this.kind);
    } catch (e) {
      globalThis.reportError?.(e);
      channel.close();
    }
  }

  /**
   * `peer` was dropped for the session (`NostrSignaler.dropPeer`): end a negotiation with it
   * and its video-room connection. Its connections that opened are closed by the signaler.
   */
  dropPeer(peer: string): void {
    const n = this.#negotiating.get(peer);
    if (n !== undefined) {
      n.abort.abort();
      closeConnection(n.pc);
    }
    const v = this.#videoConns.get(peer);
    if (v !== undefined) {
      this.#videoConns.delete(peer);
      closeConnection(v);
    }
  }

  /**
   * Leave: our `disconnect` to the relays, then close every connection still negotiating
   * (connections already reported belong to the engine) and send no further events.
   */
  destroy(): void {
    if (this.#destroyed) return;
    if (this.#room !== null) {
      try {
        this.#publish(this.#s.session.disconnect(this.#room, nowSeconds()));
      } catch {
        // best effort
      }
    }
    this.#destroyed = true;
    if (this.#timer !== null) clearInterval(this.#timer);
    this.#timer = null;
    if (this.#due !== null) clearTimeout(this.#due);
    this.#due = null;
    this.#unsubscribe?.();
    this.#unsubscribe = null;
    for (const n of this.#negotiating.values()) {
      n.abort.abort();
      n.pc.close();
    }
    this.#negotiating.clear();
    for (const pc of this.#videoConns.values()) pc.close();
    this.#videoConns.clear();
    this.#listeners.clear();
    this.#room?.free();
    this.#room = null;
    this.#forget();
  }
}
